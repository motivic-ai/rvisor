#!/usr/bin/env python3
"""Computer-use agent loop built on `rvisor.DesktopSandbox` (pure stdlib).

Run an offline simulated session (zero network or API keys):
    PYTHONPATH=python/src python3 examples/computer_use/agent.py --demo

Run against a live Vivid desktop sandbox (requires a running rvisor stack with
the Vivid desktop fixture built via `cargo xtask fixtures --vivid --vivid-desktop`):
    source /tmp/rvisor-demo/stack.env
    PYTHONPATH=python/src python3 examples/computer_use/agent.py \
        --goal "Open example.com and inspect the page"
"""

from __future__ import annotations

import argparse
import base64
from dataclasses import asdict, dataclass
import hashlib
import json
import os
import sys
import time
from typing import Any, Callable, Mapping, Protocol, Sequence
import urllib.request

# Minimal valid 1x1 opaque PNG (used by SimulatedDesktop in --demo mode).
_SIMULATED_PNG = base64.b64decode(
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII="
)


@dataclass(frozen=True)
class Click:
    x: int
    y: int
    button: int = 1
    reason: str = ""


@dataclass(frozen=True)
class TypeText:
    text: str
    reason: str = ""


@dataclass(frozen=True)
class Press:
    key: str
    reason: str = ""


@dataclass(frozen=True)
class Wait:
    seconds: float = 0.5
    reason: str = ""


@dataclass(frozen=True)
class Done:
    summary: str


Action = Click | TypeText | Press | Wait | Done


def parse_action(payload: Mapping[str, Any]) -> Action:
    """Parse a JSON action dictionary produced by a planner into a typed `Action`."""
    kind = str(payload.get("type", "")).strip().lower()
    reason = str(payload.get("reason", ""))
    if kind == "click":
        return Click(
            x=int(payload["x"]),
            y=int(payload["y"]),
            button=int(payload.get("button", 1)),
            reason=reason,
        )
    if kind in ("type", "type_text"):
        return TypeText(text=str(payload["text"]), reason=reason)
    if kind == "press":
        return Press(key=str(payload["key"]), reason=reason)
    if kind == "wait":
        return Wait(seconds=float(payload.get("seconds", 0.5)), reason=reason)
    if kind == "done":
        return Done(summary=str(payload.get("summary", "Goal completed")))
    raise ValueError(f"unsupported action type: {kind!r}")


def _action_to_dict(action: Action) -> dict[str, Any]:
    if isinstance(action, Click):
        return {"type": "click", **asdict(action)}
    if isinstance(action, TypeText):
        return {"type": "type_text", **asdict(action)}
    if isinstance(action, Press):
        return {"type": "press", **asdict(action)}
    if isinstance(action, Wait):
        return {"type": "wait", **asdict(action)}
    return {"type": "done", **asdict(action)}


@dataclass(frozen=True)
class StepTrace:
    step: int
    action: Action
    screenshot_bytes: int
    screenshot_sha256: str

    def to_dict(self) -> dict[str, Any]:
        return {
            "step": self.step,
            "action": _action_to_dict(self.action),
            "screenshot_bytes": self.screenshot_bytes,
            "screenshot_sha256": self.screenshot_sha256,
        }


@dataclass(frozen=True)
class RunSummary:
    goal: str
    completed: bool
    summary: str
    steps: tuple[StepTrace, ...]
    vnc_url: str | None = None
    cdp_url: str | None = None

    def to_dict(self) -> dict[str, Any]:
        return {
            "goal": self.goal,
            "completed": self.completed,
            "summary": self.summary,
            "vnc_url": self.vnc_url,
            "cdp_url": self.cdp_url,
            "steps": [trace.to_dict() for trace in self.steps],
        }


class DesktopController(Protocol):
    @property
    def vnc_url(self) -> str | None: ...

    @property
    def cdp_url(self) -> str | None: ...

    def geometry(self) -> tuple[int, int]: ...

    def screenshot(self) -> bytes: ...

    def click(self, x: int, y: int, *, button: int = 1) -> None: ...

    def type_text(self, text: str) -> None: ...

    def press(self, key: str) -> None: ...


class Planner(Protocol):
    def next_action(
        self,
        *,
        goal: str,
        step: int,
        geometry: tuple[int, int],
        screenshot_png: bytes,
        history: Sequence[StepTrace],
    ) -> Action: ...


class ScriptedPlanner:
    """Deterministic planner for demos, smoke tests, and reproducible scripts."""

    def __init__(self, actions: Sequence[Action] | None = None) -> None:
        self._actions: list[Action] = list(
            actions
            if actions is not None
            else (
                Press("ctrl+l", reason="Focus Chromium address bar"),
                TypeText("https://example.com", reason="Enter target URL"),
                Press("Return", reason="Navigate to target URL"),
                Click(640, 360, button=1, reason="Focus main page content"),
                Done("Navigated to https://example.com and inspected the page."),
            )
        )

    def next_action(
        self,
        *,
        goal: str,
        step: int,
        geometry: tuple[int, int],
        screenshot_png: bytes,
        history: Sequence[StepTrace],
    ) -> Action:
        idx = step - 1
        if idx < len(self._actions):
            return self._actions[idx]
        return Done(f"Completed scripted plan for goal: {goal}")


class VisionApiPlanner:
    """Zero-dependency OpenAI- or Anthropic-compatible JSON vision planner over `urllib.request`."""

    _SYSTEM_PROMPT = (
        "You control a Linux desktop via screenshots. Respond with ONLY a single JSON object "
        "matching one of:\n"
        '  {"type":"click","x":100,"y":200,"button":1,"reason":"..."}\n'
        '  {"type":"type_text","text":"...","reason":"..."}\n'
        '  {"type":"press","key":"Return","reason":"..."}\n'
        '  {"type":"wait","seconds":1.0,"reason":"..."}\n'
        '  {"type":"done","summary":"..."}\n'
    )

    def __init__(
        self,
        *,
        provider: str,
        model: str,
        api_key: str,
        base_url: str | None = None,
        timeout: float = 45.0,
    ) -> None:
        prov = provider.strip().lower()
        if prov not in ("openai", "anthropic"):
            raise ValueError(f"provider must be 'openai' or 'anthropic', got {provider!r}")
        self.provider = prov
        self.model = model
        self.api_key = api_key
        self.base_url = (
            base_url.rstrip("/")
            if base_url
            else (
                "https://api.openai.com/v1"
                if prov == "openai"
                else "https://api.anthropic.com/v1"
            )
        )
        self.timeout = timeout

    def next_action(
        self,
        *,
        goal: str,
        step: int,
        geometry: tuple[int, int],
        screenshot_png: bytes,
        history: Sequence[StepTrace],
    ) -> Action:
        img_b64 = base64.b64encode(screenshot_png).decode("ascii")
        history_lines = [
            f"step {t.step}: {json.dumps(_action_to_dict(t.action))}" for t in history[-8:]
        ]
        user_text = (
            f"Goal: {goal}\n"
            f"Step: {step}\n"
            f"Screen geometry: {geometry[0]}x{geometry[1]}\n"
            f"Recent actions:\n" + ("\n".join(history_lines) if history_lines else "(none)")
        )
        if self.provider == "openai":
            raw_text = self._call_openai(user_text, img_b64)
        else:
            raw_text = self._call_anthropic(user_text, img_b64)
        return parse_action(_extract_json_object(raw_text))

    def _call_openai(self, user_text: str, img_b64: str) -> str:
        body = {
            "model": self.model,
            "response_format": {"type": "json_object"},
            "messages": [
                {"role": "system", "content": self._SYSTEM_PROMPT},
                {
                    "role": "user",
                    "content": [
                        {"type": "text", "text": user_text},
                        {
                            "type": "image_url",
                            "image_url": {"url": f"data:image/png;base64,{img_b64}"},
                        },
                    ],
                },
            ],
        }
        data = self._post_json(
            f"{self.base_url}/chat/completions",
            body,
            headers={"Authorization": f"Bearer {self.api_key}"},
        )
        return str(data["choices"][0]["message"]["content"])

    def _call_anthropic(self, user_text: str, img_b64: str) -> str:
        body = {
            "model": self.model,
            "max_tokens": 512,
            "system": self._SYSTEM_PROMPT,
            "messages": [
                {
                    "role": "user",
                    "content": [
                        {
                            "type": "image",
                            "source": {
                                "type": "base64",
                                "media_type": "image/png",
                                "data": img_b64,
                            },
                        },
                        {"type": "text", "text": user_text},
                    ],
                }
            ],
        }
        data = self._post_json(
            f"{self.base_url}/messages",
            body,
            headers={
                "x-api-key": self.api_key,
                "anthropic-version": "2023-06-01",
            },
        )
        blocks = data.get("content", [])
        return "".join(str(b.get("text", "")) for b in blocks if b.get("type") == "text")

    def _post_json(
        self,
        url: str,
        payload: Mapping[str, Any],
        *,
        headers: Mapping[str, str],
    ) -> dict[str, Any]:
        req = urllib.request.Request(
            url,
            data=json.dumps(payload).encode("utf-8"),
            headers={"Content-Type": "application/json", **headers},
            method="POST",
        )
        with urllib.request.urlopen(req, timeout=self.timeout) as resp:
            return json.loads(resp.read().decode("utf-8"))


def _extract_json_object(raw: str) -> dict[str, Any]:
    text = raw.strip()
    if text.startswith("```"):
        lines = [ln for ln in text.splitlines() if not ln.strip().startswith("```")]
        text = "\n".join(lines).strip()
    start = text.find("{")
    end = text.rfind("}")
    if start == -1 or end == -1 or end < start:
        raise ValueError(f"planner response did not contain a JSON object: {raw!r}")
    parsed = json.loads(text[start : end + 1])
    if not isinstance(parsed, dict):
        raise ValueError(f"expected JSON object from planner, got {type(parsed).__name__}")
    return parsed


class SimulatedDesktop:
    """Offline simulated desktop used by `--demo` and unit tests."""

    def __init__(self, width: int = 1280, height: int = 720) -> None:
        self._width = width
        self._height = height
        self.events: list[tuple[str, Any]] = []
        self.vnc_url = "http://127.0.0.1:6080/vnc.html"
        self.cdp_url = "http://127.0.0.1:9222"

    def geometry(self) -> tuple[int, int]:
        return (self._width, self._height)

    def screenshot(self) -> bytes:
        self.events.append(("screenshot", None))
        return _SIMULATED_PNG

    def click(self, x: int, y: int, *, button: int = 1) -> None:
        self.events.append(("click", (x, y, button)))

    def type_text(self, text: str) -> None:
        self.events.append(("type_text", text))

    def press(self, key: str) -> None:
        self.events.append(("press", key))


def run_agent(
    desktop: DesktopController,
    goal: str,
    planner: Planner,
    *,
    max_steps: int = 10,
    sleep_fn: Callable[[float], None] = time.sleep,
) -> RunSummary:
    """Execute the screenshot -> plan -> act computer-use loop against `desktop`."""
    if max_steps < 1:
        raise ValueError(f"max_steps must be >= 1, got {max_steps!r}")

    geometry = desktop.geometry()
    traces: list[StepTrace] = []

    for step in range(1, max_steps + 1):
        png = desktop.screenshot()
        digest = hashlib.sha256(png).hexdigest()
        action = planner.next_action(
            goal=goal,
            step=step,
            geometry=geometry,
            screenshot_png=png,
            history=traces,
        )
        traces.append(
            StepTrace(
                step=step,
                action=action,
                screenshot_bytes=len(png),
                screenshot_sha256=digest,
            )
        )
        if isinstance(action, Click):
            desktop.click(action.x, action.y, button=action.button)
        elif isinstance(action, TypeText):
            desktop.type_text(action.text)
        elif isinstance(action, Press):
            desktop.press(action.key)
        elif isinstance(action, Wait):
            sleep_fn(action.seconds)
        elif isinstance(action, Done):
            return RunSummary(
                goal=goal,
                completed=True,
                summary=action.summary,
                steps=tuple(traces),
                vnc_url=desktop.vnc_url,
                cdp_url=desktop.cdp_url,
            )
        else:
            raise TypeError(f"unexpected action type: {type(action).__name__}")

    return RunSummary(
        goal=goal,
        completed=False,
        summary=f"Reached max_steps ({max_steps}) without completing goal.",
        steps=tuple(traces),
        vnc_url=desktop.vnc_url,
        cdp_url=desktop.cdp_url,
    )


def _select_live_planner(args: argparse.Namespace) -> Planner:
    provider = args.provider
    if provider == "scripted":
        return ScriptedPlanner()
    if provider == "openai" or (provider == "auto" and os.environ.get("OPENAI_API_KEY")):
        api_key = os.environ.get("OPENAI_API_KEY", "")
        if not api_key:
            raise SystemExit("OPENAI_API_KEY is required for --provider openai")
        return VisionApiPlanner(
            provider="openai",
            model=args.model or "gpt-4o-mini",
            api_key=api_key,
            base_url=args.api_base_url,
        )
    if provider == "anthropic" or (provider == "auto" and os.environ.get("ANTHROPIC_API_KEY")):
        api_key = os.environ.get("ANTHROPIC_API_KEY", "")
        if not api_key:
            raise SystemExit("ANTHROPIC_API_KEY is required for --provider anthropic")
        return VisionApiPlanner(
            provider="anthropic",
            model=args.model or "claude-3-5-sonnet-latest",
            api_key=api_key,
            base_url=args.api_base_url,
        )
    return ScriptedPlanner()


def _build_arg_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        description="Computer-use agent loop for rvisor.DesktopSandbox."
    )
    parser.add_argument(
        "--demo",
        action="store_true",
        help="Run an offline simulated desktop session with zero network or API keys.",
    )
    parser.add_argument(
        "--goal",
        default="Navigate to https://example.com and inspect the page.",
        help="Natural-language goal for the computer-use agent.",
    )
    parser.add_argument(
        "--max-steps",
        type=int,
        default=10,
        help="Maximum screenshot/plan/act iterations (default: 10).",
    )
    parser.add_argument(
        "--provider",
        choices=("auto", "scripted", "openai", "anthropic"),
        default="auto",
        help="Planner backend in live mode (default: auto).",
    )
    parser.add_argument("--model", default=None, help="Vision model name for openai/anthropic.")
    parser.add_argument("--api-base-url", default=None, help="Optional custom API base URL.")
    parser.add_argument("--image", default=None, help="Optional Vivid desktop image/spec.")
    parser.add_argument("--resolution", default="1280x720x24", help="X11 desktop resolution.")
    parser.add_argument("--start-url", default="about:blank", help="Initial Chromium URL.")
    parser.add_argument("--vnc-password", default=None, help="Optional VNC password.")
    parser.add_argument("--ready-timeout", type=float, default=30.0, help="Readiness timeout (s).")
    parser.add_argument("--json", action="store_true", help="Emit JSON RunSummary on stdout.")
    return parser


def main(argv: Sequence[str] | None = None) -> int:
    args = _build_arg_parser().parse_args(argv)

    if args.demo:
        desktop = SimulatedDesktop()
        summary = run_agent(
            desktop,
            goal=args.goal,
            planner=ScriptedPlanner(),
            max_steps=args.max_steps,
            sleep_fn=lambda _: None,
        )
    else:
        from rvisor.desktop import DesktopSandbox

        planner = _select_live_planner(args)
        with DesktopSandbox.create(
            image=args.image,
            resolution=args.resolution,
            start_url=args.start_url,
            vnc_password=args.vnc_password,
            ready_timeout=args.ready_timeout,
        ) as desktop:
            if not args.json:
                print(f"Desktop sandbox: {desktop.id}")
                if desktop.vnc_url:
                    print(f"noVNC URL:       {desktop.vnc_url}")
                if desktop.cdp_url:
                    print(f"Chromium CDP:    {desktop.cdp_url}")
            summary = run_agent(
                desktop,
                goal=args.goal,
                planner=planner,
                max_steps=args.max_steps,
            )

    if args.json:
        print(json.dumps(summary.to_dict(), indent=2))
    else:
        status = "COMPLETED" if summary.completed else "STOPPED"
        print(f"[{status}] {summary.summary} ({len(summary.steps)} steps)")
        for trace in summary.steps:
            print(
                f"  step {trace.step}: {_action_to_dict(trace.action)} "
                f"(png={trace.screenshot_bytes}B sha256={trace.screenshot_sha256[:12]})"
            )
    return 0 if summary.completed else 1


if __name__ == "__main__":
    sys.exit(main())
