"""Crash-safe JSONL operation history recording and streaming reader.

Each operation writes and flushes (`flush()`, not `fsync`) two JSONL records so a
`SIGKILL` at any point loses at most the final partial line:
  1. `start` before the adapter call (carrying everything needed for ambiguity).
  2. `end` after the adapter call (carrying outcome, result, and `end_ns`).

An unmatched `start` is treated as `ambiguous` by the checker. Timestamps come
from each client's local `time.monotonic_ns()` and are never compared across clients.
"""

from __future__ import annotations

import json
import os
from pathlib import Path
import threading
import time
from typing import Any, Iterator, Mapping, TextIO

OUTCOME_OK = "ok"
OUTCOME_REJECTED = "rejected"
OUTCOME_AMBIGUOUS = "ambiguous"
VALID_OUTCOMES: frozenset[str] = frozenset({OUTCOME_OK, OUTCOME_REJECTED, OUTCOME_AMBIGUOUS})

_UNSET: Any = object()


def _is_int(val: Any) -> bool:
    return isinstance(val, int) and not isinstance(val, bool)


class _BaseRecorder:
    """Shared sequencing and mark-file tracking for file and in-memory recorders."""

    def __init__(self, *, mark_file: str | Path | None = None) -> None:
        self._lock = threading.Lock()
        self._client_seq: dict[str, int] = {}
        self._mark_path: Path | None = None if mark_file is None else Path(mark_file)
        self._marked = False
        self._marked_at: float | None = None

    def _emit_locked(self, rec: dict[str, Any]) -> None:
        raise NotImplementedError

    def _is_marked_locked(self) -> bool:
        if not self._marked and self._mark_path is not None and os.path.exists(self._mark_path):
            self._marked = True
            self._marked_at = time.monotonic()
        return self._marked

    def mark_seen_at(self) -> float | None:
        """Return monotonic seconds when `mark_file` was first observed, or None."""
        with self._lock:
            if self._is_marked_locked():
                return self._marked_at
            return None

    def write_meta(
        self,
        *,
        workload: str,
        adapter: str,
        labels: Mapping[str, str],
        extra: Mapping[str, Any] | None = None,
    ) -> None:
        rec: dict[str, Any] = {
            "type": "meta",
            "workload": str(workload),
            "adapter": str(adapter),
            "labels": {str(k): str(v) for k, v in labels.items()},
        }
        if extra:
            rec["extra"] = dict(extra)
        with self._lock:
            self._emit_locked(rec)

    def start_op(
        self,
        *,
        workload: str,
        client: str,
        op: str,
        key: str | None,
        value: Any,
        start_ns: int,
        intended_ns: int | None = None,
        meta: Mapping[str, Any] | None = None,
    ) -> int:
        with self._lock:
            seq = self._client_seq.get(client, 0)
            self._client_seq[client] = seq + 1
            rec: dict[str, Any] = {
                "type": "start",
                "workload": workload,
                "client": client,
                "seq": seq,
                "op": op,
                "key": key,
                "value": value,
                "start_ns": int(start_ns),
            }
            if intended_ns is not None:
                rec["intended_ns"] = int(intended_ns)
            if meta:
                rec["meta"] = dict(meta)
            self._emit_locked(rec)
            return seq

    def end_op(
        self,
        *,
        workload: str,
        client: str,
        seq: int,
        outcome: str,
        end_ns: int,
        key: str | None = _UNSET,
        value: Any = _UNSET,
        meta: Mapping[str, Any] | None = None,
    ) -> None:
        if outcome not in VALID_OUTCOMES:
            raise ValueError(f"invalid outcome {outcome!r}")
        with self._lock:
            rec: dict[str, Any] = {
                "type": "end",
                "workload": workload,
                "client": client,
                "seq": int(seq),
                "outcome": outcome,
                "end_ns": int(end_ns),
            }
            if key is not _UNSET:
                rec["key"] = key
            if value is not _UNSET:
                rec["value"] = value
            if meta:
                rec["meta"] = dict(meta)
            if self._is_marked_locked():
                rec["after_mark"] = True
            self._emit_locked(rec)


class HistoryRecorder(_BaseRecorder):
    """Thread-safe crash-safe JSONL writer that flushes to the OS after every record."""

    def __init__(
        self,
        path: str | Path,
        *,
        workload: str | None = None,
        adapter: str | None = None,
        labels: Mapping[str, str] | None = None,
        extra: Mapping[str, Any] | None = None,
        mark_file: str | Path | None = None,
    ) -> None:
        super().__init__(mark_file=mark_file)
        self._path = Path(path)
        self._path.parent.mkdir(parents=True, exist_ok=True)
        self._fh: TextIO = self._path.open("w", encoding="utf-8")
        self._closed = False
        if workload is not None or adapter is not None or labels is not None or extra is not None:
            self.write_meta(workload=workload or "", adapter=adapter or "", labels=dict(labels or {}), extra=extra)

    @property
    def path(self) -> Path:
        return self._path

    def _emit_locked(self, rec: dict[str, Any]) -> None:
        if self._closed:
            raise RuntimeError("HistoryRecorder is closed")
        self._fh.write(json.dumps(rec, separators=(",", ":")) + "\n")
        self._fh.flush()

    def flush(self) -> None:
        with self._lock:
            if not self._closed:
                self._fh.flush()

    def close(self) -> None:
        with self._lock:
            if self._closed:
                return
            self._closed = True
            self._fh.flush()
            self._fh.close()

    def __enter__(self) -> HistoryRecorder:
        return self

    def __exit__(self, exc_type: Any, exc: Any, tb: Any) -> None:
        self.close()


class InMemoryRecorder(_BaseRecorder):
    """In-memory recorder with the same interface as `HistoryRecorder`."""

    def __init__(
        self,
        *,
        workload: str | None = None,
        adapter: str | None = None,
        labels: Mapping[str, str] | None = None,
        extra: Mapping[str, Any] | None = None,
        mark_file: str | Path | None = None,
    ) -> None:
        super().__init__(mark_file=mark_file)
        self.records: list[dict[str, Any]] = []
        if workload is not None or adapter is not None or labels is not None or extra is not None:
            self.write_meta(workload=workload or "", adapter=adapter or "", labels=dict(labels or {}), extra=extra)

    def _emit_locked(self, rec: dict[str, Any]) -> None:
        self.records.append(rec)

    def flush(self) -> None:
        pass

    def close(self) -> None:
        pass


class BadHistoryError(ValueError):
    """Raised when a history file is missing, unreadable, or malformed."""


def _validate_record(obj: dict[str, Any], where: str) -> None:
    rtype = obj.get("type")
    if rtype == "meta":
        return
    if rtype == "start":
        for field in ("workload", "client", "seq", "op", "start_ns"):
            if field not in obj:
                raise BadHistoryError(f"missing required field {field!r} in {where}")
        if not _is_int(obj["seq"]) or not _is_int(obj["start_ns"]):
            raise BadHistoryError(f"seq and start_ns must be int in {where}")
        if obj.get("intended_ns") is not None and not _is_int(obj["intended_ns"]):
            raise BadHistoryError(f"intended_ns must be int in {where}")
        return
    if rtype == "end":
        for field in ("workload", "client", "seq", "outcome", "end_ns"):
            if field not in obj:
                raise BadHistoryError(f"missing required field {field!r} in {where}")
        if not _is_int(obj["seq"]) or not _is_int(obj["end_ns"]):
            raise BadHistoryError(f"seq and end_ns must be int in {where}")
        if obj["outcome"] not in VALID_OUTCOMES:
            raise BadHistoryError(f"invalid outcome {obj['outcome']!r} in {where}")
        return
    raise BadHistoryError(f"invalid or missing record type {rtype!r} in {where}")


def iter_history_file(path: str | Path) -> Iterator[dict[str, Any]]:
    """Stream parsed JSON records from one JSONL history file.

    A truncated partial JSON or UTF-8 line (e.g. from a `SIGKILL` mid-write) is
    tolerated only when it is the final non-empty line of the file.
    """
    p = Path(path)
    try:
        fh = p.open("rb")
    except OSError as exc:
        raise BadHistoryError(f"cannot open history file {p}: {exc}") from exc

    with fh:
        pending_error: BadHistoryError | None = None
        for line_no, raw in enumerate(fh, start=1):
            stripped = raw.strip()
            if not stripped:
                continue
            if pending_error is not None:
                raise pending_error
            try:
                text = stripped.decode("utf-8")
                obj = json.loads(text)
            except (UnicodeDecodeError, json.JSONDecodeError) as exc:
                pending_error = BadHistoryError(f"malformed JSON/UTF-8 in {p}:{line_no}: {exc}")
                continue
            if not isinstance(obj, dict):
                raise BadHistoryError(f"expected JSON object in {p}:{line_no}, got {type(obj).__name__}")
            _validate_record(obj, f"{p}:{line_no}")
            yield obj
