#!/usr/bin/env python3
"""Unit tests for chatter_check.py."""

from __future__ import annotations

import json
import os
import subprocess
import sys
import tempfile
import unittest

from chatter_check import ChatterChecker


def make_stream(
    count: int,
    *,
    start_seq: int = 0,
    start_offset: int = 0,
    base_unix_ms: int = 1_700_000_000_000,
    tag: str = "line",
) -> tuple[bytes, list[tuple[int, int]]]:
    """Generate a valid chatter stream and return (raw_bytes, [(offset, length), ...])."""
    out = bytearray()
    spans: list[tuple[int, int]] = []
    offset = start_offset
    for i in range(count):
        seq = start_seq + i
        mono_ns = i * 1_000_000
        unix_ms = base_unix_ms + i * 10
        body = f"{tag} payload seq={seq} {'x' * ((seq * 7) % 35 + 10)}"
        line = f"{seq} {offset} {mono_ns} {unix_ms} {body}\n".encode("ascii")
        spans.append((offset, len(line)))
        out.extend(line)
        offset += len(line)
    return bytes(out), spans


class ChatterCheckerTests(unittest.TestCase):
    def test_clean_stream_awkward_run_sizes(self) -> None:
        stream, _ = make_stream(80)
        for chunk_sizes in ([1], [17], [37, 1, 251, 3, 509]):
            checker = ChatterChecker()
            pos = 0
            idx = 0
            while pos < len(stream):
                sz = chunk_sizes[idx % len(chunk_sizes)]
                idx += 1
                chunk = stream[pos : pos + sz]
                checker.feed(pos, chunk)
                pos += len(chunk)
            summary = checker.summary()
            self.assertTrue(summary["ok"], summary)
            self.assertEqual(summary["lines"], 80)
            self.assertEqual(summary["bytes"], len(stream))
            self.assertEqual(summary["gaps"], 0)
            self.assertEqual(summary["discarded_partial_bytes"], 0)

    def test_reported_gap_in_middle_of_line(self) -> None:
        stream, spans = make_stream(20)
        gap_start = spans[4][0] + 10
        gap_end = spans[9][0] + 12
        checker = ChatterChecker()
        checker.feed(0, stream[:gap_start])
        checker.gap(gap_start, gap_end)
        checker.feed(gap_end, stream[gap_end:])
        summary = checker.summary()
        self.assertTrue(summary["ok"], summary)
        self.assertEqual(summary["gaps"], 1)
        self.assertEqual(summary["gap_bytes"], gap_end - gap_start)
        expected_discarded = 10 + (spans[9][0] + spans[9][1] - gap_end)
        self.assertEqual(summary["discarded_partial_bytes"], expected_discarded)
        # Lines 0..3 before gap (4 lines) + lines 10..19 after resync (10 lines).
        self.assertEqual(summary["lines"], 14)

    def test_unreported_jump(self) -> None:
        stream, spans = make_stream(12)
        cut1 = spans[3][0] + spans[3][1]
        cut2 = spans[6][0]
        checker = ChatterChecker()
        checker.feed(0, stream[:cut1])
        checker.feed(cut2, stream[cut2:])
        summary = checker.summary()
        self.assertFalse(summary["ok"])
        self.assertEqual(summary["violations"]["unreported_jump"]["count"], 1)
        self.assertNotIn("gap_mismatch", summary["violations"])

    def test_overlap_and_step_backwards_are_distinct(self) -> None:
        stream, spans = make_stream(15)
        end5 = spans[4][0] + spans[4][1]
        start3 = spans[3][0]
        end8 = spans[7][0] + spans[7][1]

        checker_overlap = ChatterChecker()
        checker_overlap.feed(0, stream[:end5])
        checker_overlap.feed(start3, stream[start3:end8])
        s_ov = checker_overlap.summary()
        self.assertFalse(s_ov["ok"])
        self.assertEqual(s_ov["violations"]["overlap"]["count"], 1)
        self.assertNotIn("step_backwards", s_ov["violations"])

        checker_back = ChatterChecker()
        checker_back.feed(0, stream[:end5])
        checker_back.feed(0, stream[:start3])
        s_back = checker_back.summary()
        self.assertFalse(s_back["ok"])
        self.assertEqual(s_back["violations"]["step_backwards"]["count"], 1)
        self.assertNotIn("overlap", s_back["violations"])

    def test_gap_reported_with_wrong_range(self) -> None:
        stream, spans = make_stream(12)
        cut1 = spans[2][0] + spans[2][1]
        cut2 = spans[5][0]

        # Wrong gap end.
        c1 = ChatterChecker()
        c1.feed(0, stream[:cut1])
        c1.gap(cut1, cut2 - 5)
        c1.feed(cut2, stream[cut2:])
        s1 = c1.summary()
        self.assertFalse(s1["ok"])
        self.assertEqual(s1["violations"]["gap_mismatch"]["count"], 1)
        self.assertNotIn("unreported_jump", s1["violations"])

        # Wrong gap start.
        c2 = ChatterChecker()
        c2.feed(0, stream[:cut1])
        c2.gap(cut1 + 4, cut2)
        c2.feed(cut2, stream[cut2:])
        s2 = c2.summary()
        self.assertFalse(s2["ok"])
        self.assertEqual(s2["violations"]["gap_mismatch"]["count"], 1)

        # Inverted / empty gap.
        c3 = ChatterChecker()
        c3.feed(0, stream[:cut1])
        c3.gap(cut1, cut1)
        self.assertEqual(c3.summary()["violations"]["gap_mismatch"]["count"], 1)

    def test_spliced_streams_on_line_boundary_caught_by_offset(self) -> None:
        stream_a, spans_a = make_stream(5, start_seq=0, start_offset=0, tag="streamA")
        # Stream B continues seq=5 cleanly, but its own offset does not match stream A's end.
        stream_b, _ = make_stream(
            5,
            start_seq=5,
            start_offset=len(stream_a) + 123,
            tag="streamB",
        )
        checker = ChatterChecker()
        checker.feed(0, stream_a)
        checker.feed(len(stream_a), stream_b)
        summary = checker.summary()
        self.assertFalse(summary["ok"])
        self.assertEqual(summary["violations"]["offset_mismatch"]["count"], 5)
        self.assertNotIn("seq_mismatch", summary["violations"])
        self.assertEqual(len(spans_a), 5)

    def test_duplicated_line(self) -> None:
        stream, spans = make_stream(6)
        line2 = stream[spans[2][0] : spans[2][0] + spans[2][1]]
        end3 = spans[2][0] + spans[2][1]
        dup_stream = stream[:end3] + line2 + stream[end3:]
        checker = ChatterChecker()
        checker.feed(0, dup_stream)
        summary = checker.summary()
        self.assertFalse(summary["ok"])
        self.assertGreaterEqual(summary["violations"]["seq_mismatch"]["count"], 1)
        self.assertGreaterEqual(summary["violations"]["offset_mismatch"]["count"], 1)

    def test_corrupted_field(self) -> None:
        stream, spans = make_stream(5)
        bad_line = b"2 notanoffset 100 1700000000020 broken body\n"
        start2 = spans[2][0]
        end2 = start2 + spans[2][1]
        corrupted = stream[:start2] + bad_line + stream[end2:]
        checker = ChatterChecker()
        checker.feed(0, corrupted)
        summary = checker.summary()
        self.assertFalse(summary["ok"])
        self.assertEqual(summary["violations"]["parse_error"]["count"], 1)

    def test_stream_starting_at_nonzero_offset(self) -> None:
        stream, spans = make_stream(12)
        start_pos = spans[3][0] + 9
        checker = ChatterChecker()
        checker.feed(start_pos, stream[start_pos:])
        summary = checker.summary()
        self.assertTrue(summary["ok"], summary)
        expected_discarded = spans[3][0] + spans[3][1] - start_pos
        self.assertEqual(summary["discarded_partial_bytes"], expected_discarded)
        # Lines 4..11 remain after discarding partial line 3.
        self.assertEqual(summary["lines"], 8)

    def test_delay_statistics_nearest_rank(self) -> None:
        base_ms = 1_700_000_000_000
        stream, spans = make_stream(100, base_unix_ms=base_ms)
        checker = ChatterChecker()
        for i, (off, length) in enumerate(spans):
            line_unix_ms = base_ms + i * 10
            # Delays are 1, 2, ..., 100 ms.
            checker.feed(off, stream[off : off + length], received_unix_ms=line_unix_ms + (i + 1))
        summary = checker.summary()
        self.assertTrue(summary["ok"], summary)
        self.assertEqual(
            summary["delay_ms"],
            {"count": 100, "p50": 50, "p99": 99, "max": 100},
        )

    def test_violations_capped_at_five_samples(self) -> None:
        checker = ChatterChecker()
        off = 0
        for _ in range(12):
            bad = b"bad\n"
            checker.feed(off, bad)
            off += len(bad)
        summary = checker.summary()
        self.assertEqual(summary["violations"]["parse_error"]["count"], 12)
        self.assertEqual(len(summary["violations"]["parse_error"]["samples"]), 5)

    def test_cli_exits_zero_on_clean_and_one_on_violation(self) -> None:
        script = os.path.join(os.path.dirname(__file__), "chatter_check.py")
        stream, _ = make_stream(25)
        with tempfile.TemporaryDirectory() as tmpdir:
            good_path = os.path.join(tmpdir, "good.log")
            bad_path = os.path.join(tmpdir, "bad.log")
            with open(good_path, "wb") as fh:
                fh.write(stream)
            with open(bad_path, "wb") as fh:
                fh.write(stream + b"corrupt line\n")

            res_good = subprocess.run(
                [sys.executable, script, good_path],
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(res_good.returncode, 0, res_good.stderr)
            parsed_good = json.loads(res_good.stdout.strip())
            self.assertTrue(parsed_good["ok"])
            self.assertEqual(parsed_good["lines"], 25)

            res_bad = subprocess.run(
                [sys.executable, script, bad_path],
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(res_bad.returncode, 1, res_bad.stderr)
            parsed_bad = json.loads(res_bad.stdout.strip())
            self.assertFalse(parsed_bad["ok"])
            self.assertEqual(parsed_bad["violations"]["parse_error"]["count"], 1)


if __name__ == "__main__":
    unittest.main()
