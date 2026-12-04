"""Guest-side helpers for processes running inside an rvisor sandbox.

Reads maintenance notices from ``/run/rvisor/maintenance`` (including the
optional 4th ``reason`` token such as ``quota_exhausted``, ``preempted``,
``idle_pause``, or ``user_terminate``) and provides a graceful ``on_exit``
signal handler helper.
"""

from __future__ import annotations

import re
import signal
from dataclasses import dataclass
from enum import Enum
from pathlib import Path
from types import FrameType
from typing import Any, Callable, Iterable

DEFAULT_GUEST_DIR = "/run/rvisor"

_ASCII_WS_RE = re.compile(r"[ \t\r\n\f]+")


class ExitReason(str, Enum):
    """Well-known maintenance and termination reason tokens."""

    QUOTA_EXHAUSTED = "quota_exhausted"
    PREEMPTED = "preempted"
    IDLE_PAUSE = "idle_pause"
    USER_TERMINATE = "user_terminate"
    MIGRATE = "migrate"
    PAUSE = "pause"
    TERMINATE = "terminate"
    RENUMBER = "renumber"
    UNKNOWN = "unknown"


@dataclass(frozen=True)
class MaintenanceEvent:
    """Active maintenance or termination notice from ``<guest_dir>/maintenance``."""

    id: str
    kind: str
    remaining_ms: int
    reason: str | None = None


def _validate_token(token: str, field_name: str) -> None:
    if not token or any(
        ord(ch) < 0x20 or 0x7F <= ord(ch) <= 0x9F or ch.isspace() for ch in token
    ):
        raise ValueError(f"invalid maintenance {field_name}: {token!r}")


def parse_maintenance_all(raw: str) -> list[MaintenanceEvent]:
    """Parse zero or more ``<id> <kind> <remaining_ms> [<reason>]`` lines.

    Raises ``ValueError`` on malformed token counts, negative or non-integer
    ``remaining_ms``, or tokens containing ASCII whitespace or control chars.
    """
    events: list[MaintenanceEvent] = []
    for line_no, raw_line in enumerate(raw.splitlines(), start=1):
        line = raw_line.strip(" \t\r\n\f")
        if not line:
            continue
        tokens = [tok for tok in _ASCII_WS_RE.split(line) if tok]
        if len(tokens) < 3:
            raise ValueError(
                f"line {line_no}: expected `<id> <kind> <remaining_ms> [<reason>]`, "
                f"got {len(tokens)} token(s)"
            )
        if len(tokens) > 4:
            raise ValueError(
                f"line {line_no}: unexpected trailing token {tokens[4]!r}"
            )

        event_id, kind, raw_remaining = tokens[0], tokens[1], tokens[2]
        reason = tokens[3] if len(tokens) == 4 else None

        _validate_token(event_id, "id")
        _validate_token(kind, "kind")
        if reason is not None:
            _validate_token(reason, "reason")

        if not (raw_remaining.isascii() and raw_remaining.isdigit()):
            raise ValueError(
                f"line {line_no}: invalid remaining_ms {raw_remaining!r}"
            )
        remaining_ms = int(raw_remaining)

        events.append(
            MaintenanceEvent(
                id=event_id,
                kind=kind,
                remaining_ms=remaining_ms,
                reason=reason,
            )
        )
    return events


def _select_primary_event(events: list[MaintenanceEvent]) -> MaintenanceEvent | None:
    if not events:
        return None
    terminates = [ev for ev in events if ev.kind == "terminate"]
    candidates = terminates if terminates else events
    return min(candidates, key=lambda ev: ev.remaining_ms)


def parse_maintenance(raw: str) -> MaintenanceEvent | None:
    """Parse ``/run/rvisor/maintenance`` content and return the primary event.

    Returns ``None`` when ``raw`` is empty or whitespace-only. When multiple
    lines are present, prefers the most urgent ``terminate`` event, falling
    back to the most urgent event overall. Raises ``ValueError`` on malformed
    lines.
    """
    events = parse_maintenance_all(raw)
    return _select_primary_event(events)


def read_maintenance_all(
    guest_dir: str | Path = DEFAULT_GUEST_DIR,
) -> list[MaintenanceEvent]:
    """Read and parse all active notices from ``<guest_dir>/maintenance``.

    Returns an empty list when the file does not exist or is empty.
    """
    path = Path(guest_dir) / "maintenance"
    try:
        raw = path.read_text(encoding="utf-8")
    except FileNotFoundError:
        return []
    return parse_maintenance_all(raw)


def read_maintenance(
    guest_dir: str | Path = DEFAULT_GUEST_DIR,
) -> MaintenanceEvent | None:
    """Read ``<guest_dir>/maintenance`` and return the primary active event.

    Returns ``None`` on ``FileNotFoundError`` or an empty file.
    """
    events = read_maintenance_all(guest_dir)
    return _select_primary_event(events)


def read_exit_reason(
    guest_dir: str | Path = DEFAULT_GUEST_DIR,
    default: str = ExitReason.UNKNOWN.value,
) -> str:
    """Read the active termination reason from ``<guest_dir>/maintenance``.

    Returns the event's 4th-token ``reason`` if present, else ``event.kind``
    for 3-token notices, else ``default`` when no active notice can be read.
    """
    try:
        event = read_maintenance(guest_dir)
    except (OSError, ValueError):
        return default
    if event is None:
        return default
    return event.reason if event.reason is not None else event.kind


def _signal_fallback_name(signum: int) -> str:
    try:
        return signal.Signals(signum).name.lower()
    except ValueError:
        return f"sig{signum}"


class OnExitHandle:
    """Handle returned by :func:`on_exit` to unregister or manage signal scope."""

    def __init__(
        self,
        *,
        callback: Callable[[str], Any],
        guest_dir: str | Path,
        signals: Iterable[int],
        chain_previous: bool,
    ) -> None:
        self._callback = callback
        self._guest_dir = Path(guest_dir)
        self._chain_previous = chain_previous
        self._fired = False
        self._reason: str | None = None
        self._active = False
        self._previous: dict[int, Any] = {}

        unique_signals: list[int] = []
        for sig in signals:
            signum = int(sig)
            if signum not in unique_signals:
                unique_signals.append(signum)

        def _handler(signum: int, frame: FrameType | None) -> None:
            if not self._fired:
                self._fired = True
                fallback = _signal_fallback_name(signum)
                reason = read_exit_reason(self._guest_dir, default=fallback)
                self._reason = reason
                self._callback(reason)
            if self._chain_previous:
                prev = self._previous.get(signum)
                if callable(prev):
                    prev(signum, frame)

        self._handler = _handler
        installed: list[int] = []
        try:
            for signum in unique_signals:
                prev = signal.getsignal(signum)
                signal.signal(signum, self._handler)
                self._previous[signum] = prev
                installed.append(signum)
        except Exception:
            for signum in installed:
                prev = self._previous.pop(signum, None)
                if prev is not None:
                    signal.signal(signum, prev)
            raise
        self._active = True

    @property
    def active(self) -> bool:
        """Whether the signal handlers are currently registered."""
        return self._active

    @property
    def fired(self) -> bool:
        """Whether the exit callback has been invoked."""
        return self._fired

    @property
    def reason(self) -> str | None:
        """The resolved exit reason passed to the callback, if fired."""
        return self._reason

    def unregister(self) -> None:
        """Restore previous signal handlers cleanly (idempotent)."""
        if not self._active:
            return
        self._active = False
        for signum, prev in self._previous.items():
            if signal.getsignal(signum) is self._handler and prev is not None:
                signal.signal(signum, prev)
        self._previous.clear()

    def __enter__(self) -> OnExitHandle:
        return self

    def __exit__(
        self,
        exc_type: type[BaseException] | None,
        exc_val: BaseException | None,
        exc_tb: Any,
    ) -> None:
        self.unregister()


def on_exit(
    callback: Callable[[str], Any],
    *,
    guest_dir: str | Path = DEFAULT_GUEST_DIR,
    signals: tuple[int, ...] = (signal.SIGTERM,),
    chain_previous: bool = True,
) -> OnExitHandle:
    """Install a graceful exit signal handler that reports the termination reason.

    When one of ``signals`` (default ``(signal.SIGTERM,)``) is delivered, reads
    ``<guest_dir>/maintenance`` to resolve the exact termination reason (the
    4th-token ``reason`` when present, falling back to ``event.kind`` for
    3-token notices, or the lowercase signal name such as ``"sigterm"`` when no
    maintenance notice exists).

    ``callback(reason)`` is invoked at most once even if multiple signals arrive.
    Use the returned :class:`OnExitHandle` as a context manager or call
    ``.unregister()`` to restore prior signal handlers.
    """
    return OnExitHandle(
        callback=callback,
        guest_dir=guest_dir,
        signals=signals,
        chain_previous=chain_previous,
    )


__all__ = [
    "DEFAULT_GUEST_DIR",
    "ExitReason",
    "MaintenanceEvent",
    "OnExitHandle",
    "on_exit",
    "parse_maintenance",
    "parse_maintenance_all",
    "read_exit_reason",
    "read_maintenance",
    "read_maintenance_all",
]
