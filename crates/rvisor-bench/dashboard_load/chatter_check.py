#!/usr/bin/env python3
"""Stream checker for `rvisor-bench chatter` output.

Line format: `<seq> <offset> <mono_ns> <unix_ms> <body> <crc>\\n`, where `<crc>`
is eight lowercase hex digits of the IEEE CRC-32 (`zlib.crc32`) over all bytes
preceding the space before `<crc>`.

Delivery delays (`received_unix_ms - unix_ms`) are summarized in fixed memory
with a histogram using 1 ms buckets for `[0, 10s)`, 100 ms buckets for
`[10s, 100s)`, 1000 ms buckets for `[100s, 3600s)`, and one overflow bucket for
`>= 3600s` (14,401 counters total). Negative delays (clock skew) are counted
separately in `negative_count`.
"""

from __future__ import annotations

import json
import math
import sys
import zlib
from typing import Any

MAX_SAMPLES_PER_KIND = 5
MAX_CARRY_BYTES = 65_536

_TIER1_LIMIT = 10_000  # 1 ms buckets: [0, 10s) -> 10,000 buckets
_TIER2_LIMIT = 100_000  # 100 ms buckets: [10s, 100s) -> 900 buckets
_TIER3_LIMIT = 3_600_000  # 1000 ms buckets: [100s, 3600s) -> 3,500 buckets
_TIER2_BASE = _TIER1_LIMIT
_TIER3_BASE = _TIER2_BASE + (_TIER2_LIMIT - _TIER1_LIMIT) // 100
_OVERFLOW_IDX = _TIER3_BASE + (_TIER3_LIMIT - _TIER2_LIMIT) // 1000
_TOTAL_BUCKETS = _OVERFLOW_IDX + 1

DELAY_BUCKET_RESOLUTION = (
    "1ms (<10s), 100ms (10s-100s), 1000ms (100s-3600s), overflow (>=3600s)"
)


class _DelayHistogram:
    """Fixed-memory delay histogram with exact count, min, max, and negative count."""

    def __init__(self) -> None:
        self._buckets: list[int] = [0] * _TOTAL_BUCKETS
        self.count: int = 0
        self.negative_count: int = 0
        self.min_ms: int | float | None = None
        self.max_ms: int | float | None = None

    def add(self, delay_ms: int | float) -> None:
        if math.isnan(delay_ms):
            return
        if delay_ms < 0:
            self.negative_count += 1
            return

        self.count += 1
        if self.min_ms is None or delay_ms < self.min_ms:
            self.min_ms = delay_ms
        if self.max_ms is None or delay_ms > self.max_ms:
            self.max_ms = delay_ms

        if delay_ms < _TIER1_LIMIT:
            idx = int(delay_ms)
        elif delay_ms < _TIER2_LIMIT:
            idx = _TIER2_BASE + int(delay_ms - _TIER1_LIMIT) // 100
        elif delay_ms < _TIER3_LIMIT:
            idx = _TIER3_BASE + int(delay_ms - _TIER2_LIMIT) // 1000
        else:
            idx = _OVERFLOW_IDX
        self._buckets[idx] += 1

    @staticmethod
    def _bucket_lower_ms(idx: int) -> int:
        if idx < _TIER2_BASE:
            return idx
        if idx < _TIER3_BASE:
            return _TIER1_LIMIT + (idx - _TIER2_BASE) * 100
        if idx < _OVERFLOW_IDX:
            return _TIER2_LIMIT + (idx - _TIER3_BASE) * 1000
        return _TIER3_LIMIT

    def percentile(self, p: int) -> int | float | None:
        if self.count == 0:
            return None
        assert self.min_ms is not None and self.max_ms is not None
        target = (p * self.count + 99) // 100
        seen = 0
        for idx, cnt in enumerate(self._buckets):
            if cnt == 0:
                continue
            seen += cnt
            if seen >= target:
                val: int | float = self._bucket_lower_ms(idx)
                if val < self.min_ms:
                    val = self.min_ms
                elif val > self.max_ms:
                    val = self.max_ms
                return val
        return self.max_ms

    def summary(self) -> dict[str, Any]:
        return {
            "count": self.count,
            "negative_count": self.negative_count,
            "min": self.min_ms,
            "p50": self.percentile(50),
            "p99": self.percentile(99),
            "max": self.max_ms,
            "bucket_resolution": DELAY_BUCKET_RESOLUTION,
        }


def _is_ascii_digits(raw: bytes) -> bool:
    return len(raw) > 0 and all(48 <= b <= 57 for b in raw)


def _is_printable_ascii(raw: bytes) -> bool:
    return len(raw) > 0 and all(0x20 <= b <= 0x7E for b in raw)


def _is_lower_hex8(raw: bytes) -> bool:
    return len(raw) == 8 and all((48 <= b <= 57) or (97 <= b <= 102) for b in raw)


class ChatterChecker:
    """Checks offset continuity, gap ranges, line framing, CRC-32, and delivery delay."""

    def __init__(self, start_offset: int | None = 0) -> None:
        if start_offset is not None and start_offset < 0:
            raise ValueError(f"start_offset must be >= 0 or None, got {start_offset}")

        self.start_offset: int | None = start_offset
        self.expected_offset: int | None = start_offset
        self.bytes_checked: int = 0
        self.lines_checked: int = 0
        self.gaps: int = 0
        self.gap_bytes: int = 0
        self.discarded_partial_bytes: int = 0
        self.unterminated_bytes: int = 0

        self._started: bool = start_offset is not None
        self._discarding_partial: bool = start_offset is not None and start_offset > 0
        self._discarded_tail: int = 0
        self._pending_gap: tuple[int, int] | None = None
        self._carry: bytearray = bytearray()
        self._carry_start: int | None = None
        self._last_seq: int | None = None

        self._violation_counts: dict[str, int] = {}
        self._violation_samples: dict[str, list[dict[str, Any]]] = {}
        self._delays = _DelayHistogram()

    def _record_violation(self, kind: str, **detail: Any) -> None:
        self._violation_counts[kind] = self._violation_counts.get(kind, 0) + 1
        samples = self._violation_samples.setdefault(kind, [])
        if len(samples) < MAX_SAMPLES_PER_KIND:
            samples.append(detail)

    def _drop_carry(self) -> None:
        self._discarded_tail = 0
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

        if offset < 0:
            self._record_violation(
                "step_backwards",
                expected=0 if self.expected_offset is None else self.expected_offset,
                offset=offset,
                length=len(raw),
            )
            return

        if not self._started:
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
                self._discarded_tail += len(raw)
                self.expected_offset = offset + len(raw)
                return
            self.discarded_partial_bytes += nl + 1
            self._discarded_tail = 0
            self._discarding_partial = False
            pos = nl + 1

        while pos < len(raw):
            nl = raw.find(b"\n", pos)
            if nl == -1:
                rem = len(raw) - pos
                if len(self._carry) + rem > MAX_CARRY_BYTES:
                    line_start = self._carry_start if self._carry else offset + pos
                    preview = bytes(self._carry[:120])
                    if len(preview) < 120:
                        preview += raw[pos : pos + (120 - len(preview))]
                    self._record_violation(
                        "parse_error",
                        offset=line_start,
                        reason="carry_limit_exceeded",
                        limit=MAX_CARRY_BYTES,
                        line=preview.decode("latin1"),
                    )
                    abandoned = len(self._carry) + rem
                    self.discarded_partial_bytes += abandoned
                    self._discarded_tail = abandoned
                    self._carry.clear()
                    self._carry_start = None
                    self._discarding_partial = True
                    self._last_seq = None
                    break
                if not self._carry:
                    self._carry_start = offset + pos
                self._carry.extend(raw[pos:])
                break

            if self._carry:
                assert self._carry_start is not None
                line_start = self._carry_start
                if len(self._carry) + (nl - pos) > MAX_CARRY_BYTES:
                    preview = bytes(self._carry[:120])
                    if len(preview) < 120:
                        preview += raw[pos : min(nl, pos + (120 - len(preview)))]
                    self._record_violation(
                        "parse_error",
                        offset=line_start,
                        reason="carry_limit_exceeded",
                        limit=MAX_CARRY_BYTES,
                        line=preview.decode("latin1"),
                    )
                    self.discarded_partial_bytes += len(self._carry) + (nl - pos) + 1
                    self._carry.clear()
                    self._carry_start = None
                    self._last_seq = None
                    pos = nl + 1
                    continue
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

    def finish(self, complete: bool = True) -> None:
        """Finalize stream checking for any leftover unterminated bytes.

        When `complete=True`, the reader claims to have the entire stream, so
        any remaining unterminated bytes are recorded as an `unterminated`
        violation as well as counted in `unterminated_bytes`. When
        `complete=False`, leftover bytes are only counted in
        `unterminated_bytes`.
        """
        if self._discarded_tail:
            self.unterminated_bytes += self._discarded_tail
            if complete:
                assert self.expected_offset is not None
                self._record_violation(
                    "unterminated",
                    offset=self.expected_offset - self._discarded_tail,
                    length=self._discarded_tail,
                    line="",
                )
            self._discarded_tail = 0
        if not self._carry:
            return
        leftover = len(self._carry)
        self.unterminated_bytes += leftover
        if complete:
            self._record_violation(
                "unterminated",
                offset=self._carry_start,
                length=leftover,
                line=bytes(self._carry[:120]).decode("latin1"),
            )
        self._carry.clear()
        self._carry_start = None

    def _check_line(
        self,
        line_start: int,
        line: bytes,
        received_unix_ms: int | float | None,
    ) -> None:
        payload, sep, crc_raw = line.rpartition(b" ")
        parts = payload.split(b" ", 4)
        if (
            sep != b" "
            or not _is_lower_hex8(crc_raw)
            or len(parts) != 5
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

        expected_crc = zlib.crc32(payload) & 0xFFFF_FFFF
        claimed_crc = int(crc_raw, 16)
        if claimed_crc != expected_crc:
            self._record_violation(
                "checksum_mismatch",
                offset=line_start,
                seq=int(parts[0]),
                expected=f"{expected_crc:08x}",
                got=crc_raw.decode("ascii"),
            )
            # Its own fields cannot be trusted, but it is one line: the next must follow the last good one by two.
            if self._last_seq is not None:
                self._last_seq += 1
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
            self._delays.add(received_unix_ms - unix_ms)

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
        return {
            "ok": self.ok,
            "bytes": self.bytes_checked,
            "lines": self.lines_checked,
            "gaps": self.gaps,
            "gap_bytes": self.gap_bytes,
            "discarded_partial_bytes": self.discarded_partial_bytes,
            "unterminated_bytes": self.unterminated_bytes,
            "violations_total": self.total_violations,
            "violations": violations,
            "delay_ms": self._delays.summary(),
        }


def check_file(
    path: str,
    chunk_size: int = 65536,
    start_offset: int = 0,
) -> ChatterChecker:
    checker = ChatterChecker(start_offset=start_offset)
    offset = start_offset
    with open(path, "rb") as fh:
        while True:
            chunk = fh.read(chunk_size)
            if not chunk:
                break
            checker.feed(offset, chunk)
            offset += len(chunk)
    checker.finish(complete=True)
    return checker


def _parse_from_offset(raw: str) -> int:
    if raw.isascii() and raw.isdigit():
        return int(raw)
    raise ValueError(f"invalid --from-offset `{raw}`: expected a non-negative integer")


def main(argv: list[str] | None = None) -> int:
    args = sys.argv[1:] if argv is None else argv
    usage = "usage: chatter_check.py [--from-offset N] FILE"
    start_offset = 0
    positional: list[str] = []

    i = 0
    while i < len(args):
        arg = args[i]
        if arg in ("-h", "--help"):
            print(usage, file=sys.stderr)
            return 0
        if arg == "--from-offset":
            i += 1
            if i >= len(args):
                print(f"error: --from-offset requires an argument\n{usage}", file=sys.stderr)
                return 2
            try:
                start_offset = _parse_from_offset(args[i])
            except ValueError as err:
                print(f"error: {err}\n{usage}", file=sys.stderr)
                return 2
        elif arg.startswith("--from-offset="):
            try:
                start_offset = _parse_from_offset(arg[len("--from-offset=") :])
            except ValueError as err:
                print(f"error: {err}\n{usage}", file=sys.stderr)
                return 2
        elif arg.startswith("-"):
            print(f"error: unknown option `{arg}`\n{usage}", file=sys.stderr)
            return 2
        else:
            positional.append(arg)
        i += 1

    if len(positional) != 1:
        print(usage, file=sys.stderr)
        return 2

    checker = check_file(positional[0], start_offset=start_offset)
    print(json.dumps(checker.summary(), separators=(",", ":")))
    return 0 if checker.ok else 1


if __name__ == "__main__":
    raise SystemExit(main())
