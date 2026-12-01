#!/usr/bin/env python3
"""Stream checker for `rvisor-bench chatter` output."""

from __future__ import annotations

import json
import sys
from typing import Any

MAX_SAMPLES_PER_KIND = 5


def _nearest_rank(sorted_values: list[int | float], percentile: int) -> int | float:
    n = len(sorted_values)
    idx = (percentile * n + 99) // 100 - 1
    if idx < 0:
        idx = 0
    elif idx >= n:
        idx = n - 1
    return sorted_values[idx]


def _is_ascii_digits(raw: bytes) -> bool:
    return len(raw) > 0 and all(48 <= b <= 57 for b in raw)


def _is_printable_ascii(raw: bytes) -> bool:
    return len(raw) > 0 and all(0x20 <= b <= 0x7E for b in raw)


class ChatterChecker:
    """Checks offset continuity, gap ranges, line framing, and delivery delay."""

    def __init__(self) -> None:
        self.expected_offset: int | None = None
        self.bytes_checked: int = 0
        self.lines_checked: int = 0
        self.gaps: int = 0
        self.gap_bytes: int = 0
        self.discarded_partial_bytes: int = 0

        self._started: bool = False
        self._discarding_partial: bool = False
        self._pending_gap: tuple[int, int] | None = None
        self._carry: bytearray = bytearray()
        self._carry_start: int | None = None
        self._last_seq: int | None = None

        self._violation_counts: dict[str, int] = {}
        self._violation_samples: dict[str, list[dict[str, Any]]] = {}
        self._delays_ms: list[int | float] = []

    def _record_violation(self, kind: str, **detail: Any) -> None:
        self._violation_counts[kind] = self._violation_counts.get(kind, 0) + 1
        samples = self._violation_samples.setdefault(kind, [])
        if len(samples) < MAX_SAMPLES_PER_KIND:
            samples.append(detail)

    def _drop_carry(self) -> None:
        if self._carry:
            self.discarded_partial_bytes += len(self._carry)
            self._carry.clear()
        self._carry_start = None

    def gap(self, start: int, end: int) -> None:
        if start < 0 or end <= start:
            self._record_violation(
                "gap_mismatch",
                expected=self.expected_offset,
                gap_start=start,
                gap_end=end,
                reason="invalid_range",
            )
            return

        if not self._started:
            self._started = True
            self.expected_offset = end
            self.gaps += 1
            self.gap_bytes += end - start
            self._discarding_partial = True
            self._pending_gap = (start, end)
            self._last_seq = None
            return

        assert self.expected_offset is not None
        if start != self.expected_offset:
            self._record_violation(
                "gap_mismatch",
                expected=self.expected_offset,
                gap_start=start,
                gap_end=end,
                reason="start_mismatch",
            )

        self._drop_carry()
        self.gaps += 1
        self.gap_bytes += end - start
        self.expected_offset = end
        self._discarding_partial = True
        self._pending_gap = (start, end)
        self._last_seq = None

    def feed(
        self,
        offset: int,
        data: bytes | bytearray | memoryview,
        received_unix_ms: int | float | None = None,
    ) -> None:
        raw = bytes(data)
        self.bytes_checked += len(raw)

        if not self._started:
            if offset < 0:
                self._record_violation(
                    "step_backwards",
                    expected=0,
                    offset=offset,
                    length=len(raw),
                )
                return
            self._started = True
            self.expected_offset = offset
            if offset > 0:
                self._discarding_partial = True
        else:
            assert self.expected_offset is not None
            expected = self.expected_offset
            if self._pending_gap is not None:
                gap_start, gap_end = self._pending_gap
                self._pending_gap = None
                if offset != expected:
                    self._record_violation(
                        "gap_mismatch",
                        expected=expected,
                        offset=offset,
                        gap_start=gap_start,
                        gap_end=gap_end,
                        reason="end_mismatch",
                    )
                    self._drop_carry()
                    self._discarding_partial = True
                    self._last_seq = None
                    self.expected_offset = offset
            elif offset != expected:
                if offset > expected:
                    self._record_violation(
                        "unreported_jump",
                        expected=expected,
                        offset=offset,
                        missing=offset - expected,
                    )
                elif offset + len(raw) > expected:
                    self._record_violation(
                        "overlap",
                        expected=expected,
                        offset=offset,
                        length=len(raw),
                        overlap_bytes=expected - offset,
                    )
                else:
                    self._record_violation(
                        "step_backwards",
                        expected=expected,
                        offset=offset,
                        length=len(raw),
                    )
                self._drop_carry()
                self._discarding_partial = True
                self._last_seq = None
                self.expected_offset = offset

        if not raw:
            return

        pos = 0
        if self._discarding_partial:
            nl = raw.find(b"\n")
            if nl == -1:
                self.discarded_partial_bytes += len(raw)
                self.expected_offset = offset + len(raw)
                return
            self.discarded_partial_bytes += nl + 1
            self._discarding_partial = False
            pos = nl + 1

        while pos < len(raw):
            nl = raw.find(b"\n", pos)
            if nl == -1:
                if not self._carry:
                    self._carry_start = offset + pos
                self._carry.extend(raw[pos:])
                break

            if self._carry:
                assert self._carry_start is not None
                line_start = self._carry_start
                self._carry.extend(raw[pos:nl])
                line = bytes(self._carry)
                self._carry.clear()
                self._carry_start = None
            else:
                line_start = offset + pos
                line = raw[pos:nl]

            self._check_line(line_start, line, received_unix_ms)
            pos = nl + 1

        self.expected_offset = offset + len(raw)

    def _check_line(
        self,
        line_start: int,
        line: bytes,
        received_unix_ms: int | float | None,
    ) -> None:
        parts = line.split(b" ", 4)
        if (
            len(parts) != 5
            or not _is_ascii_digits(parts[0])
            or not _is_ascii_digits(parts[1])
            or not _is_ascii_digits(parts[2])
            or not _is_ascii_digits(parts[3])
            or not _is_printable_ascii(parts[4])
        ):
            self._record_violation(
                "parse_error",
                offset=line_start,
                line=line[:120].decode("latin1"),
            )
            self._last_seq = None
            return

        seq = int(parts[0])
        claimed_offset = int(parts[1])
        unix_ms = int(parts[3])
        self.lines_checked += 1

        if claimed_offset != line_start:
            self._record_violation(
                "offset_mismatch",
                offset=line_start,
                claimed_offset=claimed_offset,
                seq=seq,
            )

        if self._last_seq is not None and seq != self._last_seq + 1:
            self._record_violation(
                "seq_mismatch",
                offset=line_start,
                expected_seq=self._last_seq + 1,
                seq=seq,
            )
        self._last_seq = seq

        if received_unix_ms is not None:
            self._delays_ms.append(received_unix_ms - unix_ms)

    @property
    def total_violations(self) -> int:
        return sum(self._violation_counts.values())

    @property
    def ok(self) -> bool:
        return self.total_violations == 0

    def summary(self) -> dict[str, Any]:
        violations = {
            kind: {
                "count": self._violation_counts[kind],
                "samples": list(self._violation_samples[kind]),
            }
            for kind in sorted(self._violation_counts)
        }
        if self._delays_ms:
            sorted_delays = sorted(self._delays_ms)
            delay_stats: dict[str, Any] = {
                "count": len(sorted_delays),
                "p50": _nearest_rank(sorted_delays, 50),
                "p99": _nearest_rank(sorted_delays, 99),
                "max": sorted_delays[-1],
            }
        else:
            delay_stats = {"count": 0, "p50": None, "p99": None, "max": None}

        return {
            "ok": self.ok,
            "bytes": self.bytes_checked,
            "lines": self.lines_checked,
            "gaps": self.gaps,
            "gap_bytes": self.gap_bytes,
            "discarded_partial_bytes": self.discarded_partial_bytes,
            "violations_total": self.total_violations,
            "violations": violations,
            "delay_ms": delay_stats,
        }


def check_file(path: str, chunk_size: int = 65536) -> ChatterChecker:
    checker = ChatterChecker()
    offset = 0
    with open(path, "rb") as fh:
        while True:
            chunk = fh.read(chunk_size)
            if not chunk:
                break
            checker.feed(offset, chunk)
            offset += len(chunk)
    return checker


def main(argv: list[str] | None = None) -> int:
    args = sys.argv[1:] if argv is None else argv
    if len(args) != 1 or args[0] in ("-h", "--help"):
        print("usage: chatter_check.py FILE", file=sys.stderr)
        return 2
    checker = check_file(args[0])
    print(json.dumps(checker.summary(), separators=(",", ":")))
    return 0 if checker.ok else 1


if __name__ == "__main__":
    raise SystemExit(main())
