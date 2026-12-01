"""JSONL operation history recording and streaming reader.

Each operation line is one compact JSON object with:
  workload, client, op, key, value, outcome, start_ns, end_ns
plus optional `seq` (per-client monotonic counter) and `meta` (extra structured info).
Metadata header lines carry `"type": "meta"` with adapter name and `labels`.

Timestamps (`start_ns`, `end_ns`) come from each client's local `time.monotonic_ns()`
and are used strictly for per-operation latency calculations: checkers never compare
timestamps across clients.
"""

from __future__ import annotations

import json
from pathlib import Path
import threading
import time
from typing import Any, Iterator, Mapping, TextIO

OUTCOME_OK = "ok"
OUTCOME_REJECTED = "rejected"
OUTCOME_AMBIGUOUS = "ambiguous"
VALID_OUTCOMES: frozenset[str] = frozenset(
    {OUTCOME_OK, OUTCOME_REJECTED, OUTCOME_AMBIGUOUS}
)


class HistoryRecorder:
    """Thread-safe JSONL writer for operation histories.

    Flushes periodically so external observers (such as failover drivers) can
    inspect committed progress while a workload is still running without paying
    an OS flush on every operation.
    """

    def __init__(
        self,
        path: str | Path,
        *,
        workload: str | None = None,
        adapter: str | None = None,
        labels: Mapping[str, str] | None = None,
        flush_every: int = 32,
        flush_interval_s: float = 0.1,
    ) -> None:
        self._path = Path(path)
        self._path.parent.mkdir(parents=True, exist_ok=True)
        self._fh: TextIO = self._path.open("w", encoding="utf-8", buffering=65536)
        self._lock = threading.Lock()
        self._client_seq: dict[str, int] = {}
        self._pending_flush = 0
        self._flush_every = max(1, int(flush_every))
        self._flush_interval_s = max(0.01, float(flush_interval_s))
        self._last_flush = time.monotonic()
        self._closed = False

        if workload is not None or adapter is not None or labels is not None:
            self.write_meta(
                workload=workload or "",
                adapter=adapter or "",
                labels=dict(labels or {}),
            )

    @property
    def path(self) -> Path:
        return self._path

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
        line = json.dumps(rec, separators=(",", ":")) + "\n"
        with self._lock:
            if self._closed:
                raise RuntimeError("HistoryRecorder is closed")
            self._fh.write(line)
            self._fh.flush()
            self._pending_flush = 0
            self._last_flush = time.monotonic()

    def record(
        self,
        *,
        workload: str,
        client: str,
        op: str,
        key: str | None,
        value: Any,
        outcome: str,
        start_ns: int,
        end_ns: int,
        meta: Mapping[str, Any] | None = None,
    ) -> None:
        if outcome not in VALID_OUTCOMES:
            raise ValueError(f"invalid outcome {outcome!r}")
        with self._lock:
            if self._closed:
                raise RuntimeError("HistoryRecorder is closed")
            seq = self._client_seq.get(client, 0)
            self._client_seq[client] = seq + 1
            rec: dict[str, Any] = {
                "workload": workload,
                "client": client,
                "op": op,
                "key": key,
                "value": value,
                "outcome": outcome,
                "start_ns": int(start_ns),
                "end_ns": int(end_ns),
                "seq": seq,
            }
            if meta:
                rec["meta"] = dict(meta)
            self._fh.write(json.dumps(rec, separators=(",", ":")) + "\n")
            self._pending_flush += 1
            now = time.monotonic()
            if (
                self._pending_flush >= self._flush_every
                or (now - self._last_flush) >= self._flush_interval_s
            ):
                self._fh.flush()
                self._pending_flush = 0
                self._last_flush = now

    def flush(self) -> None:
        with self._lock:
            if not self._closed:
                self._fh.flush()
                self._pending_flush = 0
                self._last_flush = time.monotonic()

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


class InMemoryRecorder:
    """In-memory recorder with the same interface as `HistoryRecorder` (for unit tests)."""

    def __init__(
        self,
        *,
        workload: str | None = None,
        adapter: str | None = None,
        labels: Mapping[str, str] | None = None,
    ) -> None:
        self.records: list[dict[str, Any]] = []
        self._lock = threading.Lock()
        self._client_seq: dict[str, int] = {}
        if workload is not None or adapter is not None or labels is not None:
            self.write_meta(
                workload=workload or "",
                adapter=adapter or "",
                labels=dict(labels or {}),
            )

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
            self.records.append(rec)

    def record(
        self,
        *,
        workload: str,
        client: str,
        op: str,
        key: str | None,
        value: Any,
        outcome: str,
        start_ns: int,
        end_ns: int,
        meta: Mapping[str, Any] | None = None,
    ) -> None:
        if outcome not in VALID_OUTCOMES:
            raise ValueError(f"invalid outcome {outcome!r}")
        with self._lock:
            seq = self._client_seq.get(client, 0)
            self._client_seq[client] = seq + 1
            rec: dict[str, Any] = {
                "workload": workload,
                "client": client,
                "op": op,
                "key": key,
                "value": value,
                "outcome": outcome,
                "start_ns": int(start_ns),
                "end_ns": int(end_ns),
                "seq": seq,
            }
            if meta:
                rec["meta"] = dict(meta)
            self.records.append(rec)

    def flush(self) -> None:
        pass

    def close(self) -> None:
        pass


class BadHistoryError(ValueError):
    """Raised when a history file is missing, unreadable, or malformed."""


def iter_history_file(path: str | Path) -> Iterator[dict[str, Any]]:
    """Stream parsed JSON objects from a single JSONL history file."""
    p = Path(path)
    try:
        fh = p.open("r", encoding="utf-8")
    except OSError as exc:
        raise BadHistoryError(f"cannot open history file {p}: {exc}") from exc

    with fh:
        for line_no, raw in enumerate(fh, start=1):
            stripped = raw.strip()
            if not stripped:
                continue
            try:
                obj = json.loads(stripped)
            except json.JSONDecodeError as exc:
                raise BadHistoryError(
                    f"malformed JSON in {p}:{line_no}: {exc}"
                ) from exc
            if not isinstance(obj, dict):
                raise BadHistoryError(
                    f"expected JSON object in {p}:{line_no}, got {type(obj).__name__}"
                )
            if obj.get("type") == "meta":
                yield obj
                continue
            # Validate required fields on operation records.
            for field in ("workload", "client", "op", "outcome", "start_ns", "end_ns"):
                if field not in obj:
                    raise BadHistoryError(
                        f"missing required field {field!r} in {p}:{line_no}"
                    )
            if obj["outcome"] not in VALID_OUTCOMES:
                raise BadHistoryError(
                    f"invalid outcome {obj['outcome']!r} in {p}:{line_no}"
                )
            if not isinstance(obj["start_ns"], int) or not isinstance(obj["end_ns"], int):
                raise BadHistoryError(
                    f"start_ns and end_ns must be integers in {p}:{line_no}"
                )
            if obj["end_ns"] < obj["start_ns"]:
                raise BadHistoryError(
                    f"end_ns < start_ns in {p}:{line_no} ({obj['end_ns']} < {obj['start_ns']})"
                )
            yield obj
