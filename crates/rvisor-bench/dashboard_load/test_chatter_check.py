#!/usr/bin/env python3
"""Unit tests for chatter_check.py."""

from __future__ import annotations

import json
import os
import subprocess
import sys
import tempfile
import unittest
import zlib

from chatter_check import DELAY_BUCKET_RESOLUTION, MAX_CARRY_BYTES, ChatterChecker, _DelayHistogram


def format_chatter_line(
    seq: int,
    offset: int,
    mono_ns: int,
    unix_ms: int,
    body: bytes,
) -> bytes:
    payload = f"{seq} {offset} {mono_ns} {unix_ms} ".encode("ascii") + body
    crc = zlib.crc32(payload) & 0xFFFF_FFFF
    return payload + f" {crc:08x}\n".encode("ascii")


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
        body = f"{tag} payload seq={seq} {'x' * ((seq * 7) % 35 + 10)}".encode("ascii")
        line = format_chatter_line(seq, offset, mono_ns, unix_ms, body)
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
            checker.finish(complete=True)
            summary = checker.summary()
            self.assertTrue(summary["ok"], summary)
            self.assertEqual(summary["lines"], 80)
            self.assertEqual(summary["bytes"], len(stream))
            self.assertEqual(summary["gaps"], 0)
            self.assertEqual(summary["discarded_partial_bytes"], 0)
            self.assertEqual(summary["unterminated_bytes"], 0)

    def test_reported_gap_in_middle_of_line(self) -> None:
        stream, spans = make_stream(20)
        gap_start = spans[4][0] + 10
        gap_end = spans[9][0] + 12
        checker = ChatterChecker()
        checker.feed(0, stream[:gap_start])
        checker.gap(gap_start, gap_end)
        checker.feed(gap_end, stream[gap_end:])
        checker.finish(complete=True)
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
        bad_line = b"2 notanoffset 100 1700000000020 broken body 00000000\n"
        start2 = spans[2][0]
        end2 = start2 + spans[2][1]
        corrupted = stream[:start2] + bad_line + stream[end2:]
        checker = ChatterChecker()
        checker.feed(0, corrupted)
        summary = checker.summary()
        self.assertFalse(summary["ok"])
        self.assertEqual(summary["violations"]["parse_error"]["count"], 1)

    def test_bytes_dropped_inside_last_line_caught_by_checksum(self) -> None:
        stream, spans = make_stream(6)
        last_start, last_len = spans[-1]
        last_line = stream[last_start : last_start + last_len]
        # Drop 4 bytes from inside the body while keeping header and trailing crc intact.
        cut = last_line.find(b"payload")
        self.assertGreater(cut, 0)
        damaged_last = last_line[:cut] + last_line[cut + 4 :]
        checker = ChatterChecker()
        checker.feed(0, stream[:last_start] + damaged_last)
        checker.finish(complete=True)
        summary = checker.summary()
        self.assertFalse(summary["ok"])
        self.assertEqual(summary["violations"]["checksum_mismatch"]["count"], 1)
        self.assertEqual(summary["lines"], 5)

    def test_splice_inside_body_caught_by_checksum(self) -> None:
        stream_a, spans_a = make_stream(4, tag="alpha")
        stream_b, spans_b = make_stream(4, tag="bravo")
        last_start, last_len = spans_a[-1]
        line_a = stream_a[last_start : last_start + last_len]
        line_b = stream_b[spans_b[-1][0] : spans_b[-1][0] + spans_b[-1][1]]
        mid_a = line_a.find(b"payload") + 3
        mid_b = line_b.find(b"payload") + 3
        spliced = line_a[:mid_a] + line_b[mid_b:]

        checker = ChatterChecker()
        checker.feed(0, stream_a[:last_start] + spliced)
        checker.finish(complete=True)
        summary = checker.summary()
        self.assertFalse(summary["ok"])
        self.assertEqual(summary["violations"]["checksum_mismatch"]["count"], 1)

    def test_equal_length_substitution_in_body_and_seq_not_updated(self) -> None:
        stream, spans = make_stream(5)
        start1, len1 = spans[1]
        line1 = bytearray(stream[start1 : start1 + len1])
        idx = line1.find(b"payload")
        self.assertGreater(idx, 0)
        line1[idx] = ord("P")  # Equal-length printable ASCII substitution.

        corrupted = stream[:start1] + bytes(line1) + stream[start1 + len1 :]
        checker = ChatterChecker()
        checker.feed(0, corrupted)
        checker.finish(complete=True)
        summary = checker.summary()
        self.assertFalse(summary["ok"])
        self.assertEqual(summary["violations"]["checksum_mismatch"]["count"], 1)
        # One corrupted line is one violation: the line after it sets the sequence again.
        self.assertNotIn("seq_mismatch", summary["violations"])
        self.assertNotIn("offset_mismatch", summary["violations"])

    def test_bad_checksum_line_does_not_set_the_expected_seq_and_checking_resumes(self) -> None:
        stream, spans = make_stream(4)
        start1, len1 = spans[1]
        # Replace line 1 with a bogus seq=999 and invalid crc, keeping length irrelevant for seq check.
        bogus = f"999 {start1} 1000000 1700000000010 bogus body deadbeef\n".encode("ascii")
        # Re-emit line 2 cleanly at its new byte offset with seq=2.
        line2_off = start1 + len(bogus)
        line2 = format_chatter_line(2, line2_off, 2_000_000, 1_700_000_000_020, b"clean line 2")
        # A line whose sequence number is wrong, to show the check is live again after line 2.
        line3_off = line2_off + len(line2)
        line3 = format_chatter_line(7, line3_off, 3_000_000, 1_700_000_000_030, b"clean line, wrong seq")
        checker = ChatterChecker()
        checker.feed(0, stream[:start1] + bogus + line2 + line3)
        checker.finish(complete=True)
        summary = checker.summary()
        self.assertEqual(summary["violations"]["checksum_mismatch"]["count"], 1)
        # Line 2 is accepted (the bogus 999 was not taken as the sequence); line 3 is not.
        self.assertEqual(summary["violations"]["seq_mismatch"]["count"], 1)
        self.assertEqual(summary["violations"]["seq_mismatch"]["samples"][0]["expected_seq"], 3)

        # The bad line still counts as one line: a good line from elsewhere placed exactly after it is caught.
        elsewhere = format_chatter_line(42, line2_off, 2_000_000, 1_700_000_000_020, b"clean line 42")
        checker = ChatterChecker()
        checker.feed(0, stream[:start1] + bogus + elsewhere)
        summary = checker.summary()
        self.assertEqual(summary["violations"]["seq_mismatch"]["samples"][0]["expected_seq"], 2)

    def test_fragment_after_gap_that_parses_as_line_caught_by_checksum(self) -> None:
        stream, spans = make_stream(8)
        gap_start = spans[2][0] + 5
        gap_end = spans[5][0] + 5
        # After gap resync (first `\n`), feed a fragment that parses as a full line with matching
        # offset and 8 lowercase hex chars, while _last_seq is None (so only CRC catches it).
        resync_prefix = b"partial tail\n"
        frag_offset = gap_end + len(resync_prefix)
        fragment = f"42 {frag_offset} 5000000 1700000000050 forged fragment deadbeef\n".encode(
            "ascii"
        )
        checker = ChatterChecker()
        checker.feed(0, stream[:gap_start])
        checker.gap(gap_start, gap_end)
        checker.feed(gap_end, resync_prefix + fragment)
        checker.finish(complete=True)
        summary = checker.summary()
        self.assertFalse(summary["ok"])
        self.assertEqual(summary["violations"]["checksum_mismatch"]["count"], 1)
        self.assertNotIn("offset_mismatch", summary["violations"])
        self.assertNotIn("seq_mismatch", summary["violations"])

    def test_start_offset_default_zero_and_midstream_attach(self) -> None:
        stream, spans = make_stream(12)
        start_pos = spans[3][0] + 9

        # Default start_offset=0 flags unreported jump when first feed starts at > 0.
        c_zero = ChatterChecker()
        c_zero.feed(start_pos, stream[start_pos:])
        s_zero = c_zero.summary()
        self.assertFalse(s_zero["ok"])
        self.assertEqual(s_zero["violations"]["unreported_jump"]["count"], 1)
        self.assertEqual(s_zero["violations"]["unreported_jump"]["samples"][0]["expected"], 0)

        # start_offset=None accepts mid-stream attach and discards to first newline.
        c_any = ChatterChecker(start_offset=None)
        c_any.feed(start_pos, stream[start_pos:])
        c_any.finish(complete=True)
        s_any = c_any.summary()
        self.assertTrue(s_any["ok"], s_any)
        expected_discarded = spans[3][0] + spans[3][1] - start_pos
        self.assertEqual(s_any["discarded_partial_bytes"], expected_discarded)
        # Lines 4..11 remain after discarding partial line 3.
        self.assertEqual(s_any["lines"], 8)

        # Explicit start_offset=N accepts feed at N and flags overlap/step_backwards/jump.
        c_exact = ChatterChecker(start_offset=start_pos)
        c_exact.feed(start_pos, stream[start_pos:])
        c_exact.finish(complete=True)
        self.assertTrue(c_exact.ok)

        c_ov = ChatterChecker(start_offset=start_pos)
        c_ov.feed(start_pos - 5, stream[start_pos - 5 :])
        self.assertEqual(c_ov.summary()["violations"]["overlap"]["count"], 1)

        c_back = ChatterChecker(start_offset=start_pos)
        c_back.feed(0, stream[:10])
        self.assertEqual(c_back.summary()["violations"]["step_backwards"]["count"], 1)

        with self.assertRaises(ValueError):
            ChatterChecker(start_offset=-1)

    def test_non_printable_byte_in_body_caught_even_with_valid_crc(self) -> None:
        # Valid CRC ensures only the printable-ASCII check catches this line.
        bad_line = format_chatter_line(0, 0, 0, 1_700_000_000_000, b"bad\x01body")
        checker = ChatterChecker()
        checker.feed(0, bad_line)
        checker.finish(complete=True)
        summary = checker.summary()
        self.assertFalse(summary["ok"])
        self.assertEqual(summary["violations"]["parse_error"]["count"], 1)
        self.assertNotIn("checksum_mismatch", summary["violations"])

    def test_negative_offset_caught_at_start_and_midstream(self) -> None:
        # start_offset=None guarantees the negative-offset guard itself is exercised.
        c_any = ChatterChecker(start_offset=None)
        c_any.feed(-5, b"hello")
        s_any = c_any.summary()
        self.assertFalse(s_any["ok"])
        self.assertEqual(s_any["violations"]["step_backwards"]["count"], 1)

        c_zero = ChatterChecker()
        c_zero.feed(-1, b"hello")
        self.assertEqual(c_zero.summary()["violations"]["step_backwards"]["count"], 1)

        stream, spans = make_stream(4)
        c_mid = ChatterChecker()
        c_mid.feed(0, stream[: spans[1][0]])
        c_mid.feed(-3, b"0123456789")
        self.assertEqual(c_mid.summary()["violations"]["step_backwards"]["count"], 1)
        self.assertNotIn("overlap", c_mid.summary()["violations"])

    def test_gap_at_start_from_zero_and_later_offset(self) -> None:
        stream, spans = make_stream(12)
        gap_end = spans[4][0] + 7

        # Gap from 0 is valid for default start_offset=0.
        c0 = ChatterChecker()
        c0.gap(0, gap_end)
        c0.feed(gap_end, stream[gap_end:])
        c0.finish(complete=True)
        self.assertTrue(c0.ok, c0.summary())
        self.assertEqual(c0.summary()["gaps"], 1)

        # Gap from > 0 is a gap_mismatch for default start_offset=0.
        c1 = ChatterChecker()
        c1.gap(12, gap_end)
        c1.feed(gap_end, stream[gap_end:])
        c1.finish(complete=True)
        self.assertFalse(c1.ok)
        self.assertEqual(c1.summary()["violations"]["gap_mismatch"]["count"], 1)
        self.assertEqual(c1.summary()["violations"]["gap_mismatch"]["samples"][0]["expected"], 0)

        # Gap from later start_offset is valid when matching, mismatch otherwise.
        c2 = ChatterChecker(start_offset=12)
        c2.gap(12, gap_end)
        c2.feed(gap_end, stream[gap_end:])
        c2.finish(complete=True)
        self.assertTrue(c2.ok, c2.summary())

        c3 = ChatterChecker(start_offset=None)
        c3.gap(12, gap_end)
        c3.feed(gap_end, stream[gap_end:])
        c3.finish(complete=True)
        self.assertTrue(c3.ok, c3.summary())

    def test_two_gaps_in_a_row_contiguous_and_disjoint(self) -> None:
        stream, spans = make_stream(15)
        cut1 = spans[2][0] + 5
        mid = spans[5][0] + 3
        cut2 = spans[8][0] + 7

        # Contiguous gaps: [cut1, mid) then [mid, cut2).
        c_ok = ChatterChecker()
        c_ok.feed(0, stream[:cut1])
        c_ok.gap(cut1, mid)
        c_ok.gap(mid, cut2)
        c_ok.feed(cut2, stream[cut2:])
        c_ok.finish(complete=True)
        s_ok = c_ok.summary()
        self.assertTrue(s_ok["ok"], s_ok)
        self.assertEqual(s_ok["gaps"], 2)
        self.assertEqual(s_ok["gap_bytes"], cut2 - cut1)

        # Disjoint gaps: [cut1, mid) then [mid + 4, cut2).
        c_bad = ChatterChecker()
        c_bad.feed(0, stream[:cut1])
        c_bad.gap(cut1, mid)
        c_bad.gap(mid + 4, cut2)
        c_bad.feed(cut2, stream[cut2:])
        c_bad.finish(complete=True)
        s_bad = c_bad.summary()
        self.assertFalse(s_bad["ok"])
        self.assertEqual(s_bad["violations"]["gap_mismatch"]["count"], 1)
        self.assertEqual(
            s_bad["violations"]["gap_mismatch"]["samples"][0]["reason"], "start_mismatch"
        )

    def test_empty_runs(self) -> None:
        stream, spans = make_stream(6)
        cut = spans[3][0]
        checker = ChatterChecker()
        checker.feed(0, b"")
        checker.feed(0, stream[:cut])
        checker.feed(cut, b"")
        checker.feed(cut, stream[cut:])
        checker.feed(len(stream), b"")
        checker.finish(complete=True)
        self.assertTrue(checker.ok, checker.summary())
        self.assertEqual(checker.summary()["lines"], 6)

        # Empty run at wrong offset still flags unreported_jump.
        c_bad = ChatterChecker()
        c_bad.feed(10, b"")
        self.assertEqual(c_bad.summary()["violations"]["unreported_jump"]["count"], 1)

    def test_unterminated_final_line_finish_both_ways(self) -> None:
        stream, spans = make_stream(5)
        tail_cut = spans[-1][0] + 15
        truncated = stream[:tail_cut]
        leftover = tail_cut - spans[-1][0]

        c_complete = ChatterChecker()
        c_complete.feed(0, truncated)
        c_complete.finish(complete=True)
        s_complete = c_complete.summary()
        self.assertFalse(s_complete["ok"])
        self.assertEqual(s_complete["unterminated_bytes"], leftover)
        self.assertEqual(s_complete["violations"]["unterminated"]["count"], 1)

        c_partial = ChatterChecker()
        c_partial.feed(0, truncated)
        c_partial.finish(complete=False)
        s_partial = c_partial.summary()
        self.assertTrue(s_partial["ok"], s_partial)
        self.assertEqual(s_partial["unterminated_bytes"], leftover)
        self.assertNotIn("unterminated", s_partial["violations"])

    def test_carry_bounded_at_64kib(self) -> None:
        checker = ChatterChecker()
        chunk = b"a" * 8192
        off = 0
        # 10 * 8192 = 81920 > MAX_CARRY_BYTES without any newline.
        for _ in range(10):
            checker.feed(off, chunk)
            off += len(chunk)
        # Violation is recorded immediately once carry exceeds 64 KiB, and only once.
        mid_summary = checker.summary()
        self.assertEqual(mid_summary["violations"]["parse_error"]["count"], 1)
        self.assertLessEqual(len(checker._carry), MAX_CARRY_BYTES)

        # End the oversized garbage line, then feed valid lines and confirm resync.
        checker.feed(off, b"end\n")
        off += 4
        tail, _ = make_stream(3, start_seq=10, start_offset=off)
        checker.feed(off, tail)
        checker.finish(complete=True)
        final = checker.summary()
        self.assertEqual(final["violations"]["parse_error"]["count"], 1)
        self.assertEqual(final["lines"], 3)
        self.assertEqual(final["unterminated_bytes"], 0)

    def test_carry_bound_trip_ending_stream_reports_unterminated_offset_and_length(self) -> None:
        prefix, _ = make_stream(2)
        line_start = len(prefix)
        run1 = b"a" * 40_000
        run2 = b"b" * 30_000
        self.assertGreater(len(run1) + len(run2), MAX_CARRY_BYTES)

        # Stream ends right on the run that trips MAX_CARRY_BYTES.
        c1 = ChatterChecker()
        c1.feed(0, prefix)
        c1.feed(line_start, run1)
        c1.feed(line_start + len(run1), run2)
        c1.finish(complete=True)
        s1 = c1.summary()
        self.assertEqual(s1["lines"], 2)
        self.assertEqual(s1["violations"]["parse_error"]["count"], 1)
        self.assertEqual(s1["unterminated_bytes"], len(run1) + len(run2))
        self.assertEqual(s1["violations"]["unterminated"]["count"], 1)
        sample1 = s1["violations"]["unterminated"]["samples"][0]
        self.assertEqual((sample1["offset"], sample1["length"]), (line_start, len(run1) + len(run2)))

        # Stream continues with more bytes without a newline before ending.
        run3 = b"c" * 1234
        c2 = ChatterChecker()
        c2.feed(0, prefix)
        c2.feed(line_start, run1)
        c2.feed(line_start + len(run1), run2)
        c2.feed(line_start + len(run1) + len(run2), run3)
        c2.finish(complete=True)
        s2 = c2.summary()
        total_tail = len(run1) + len(run2) + len(run3)
        self.assertEqual(s2["unterminated_bytes"], total_tail)
        self.assertEqual(s2["violations"]["unterminated"]["count"], 1)
        sample2 = s2["violations"]["unterminated"]["samples"][0]
        self.assertEqual((sample2["offset"], sample2["length"]), (line_start, total_tail))

        # Incomplete stream counts the abandoned bytes in unterminated_bytes without a violation.
        c3 = ChatterChecker()
        c3.feed(0, prefix)
        c3.feed(line_start, run1)
        c3.feed(line_start + len(run1), run2)
        c3.finish(complete=False)
        s3 = c3.summary()
        self.assertEqual(s3["unterminated_bytes"], len(run1) + len(run2))
        self.assertNotIn("unterminated", s3["violations"])

    def test_finish_complete_twice_reports_nothing_new(self) -> None:
        stream, spans = make_stream(5)

        # Leftover in _carry.
        c_carry = ChatterChecker()
        c_carry.feed(0, stream[:-5])
        c_carry.finish(complete=True)
        s1 = c_carry.summary()
        c_carry.finish(complete=True)
        self.assertEqual(c_carry.summary(), s1)
        self.assertEqual(s1["violations"]["unterminated"]["count"], 1)

        # Leftover in _discarded_tail after a gap.
        cut = spans[3][0] + 5
        c_gap = ChatterChecker()
        c_gap.feed(0, stream[: spans[2][0]])
        c_gap.gap(spans[2][0], cut)
        c_gap.feed(cut, b"half a line")
        c_gap.finish(complete=True)
        s2 = c_gap.summary()
        c_gap.finish(complete=True)
        self.assertEqual(c_gap.summary(), s2)
        self.assertEqual(s2["violations"]["unterminated"]["count"], 1)

        # Leftover in _discarded_tail after carry bound trips.
        c_trip = ChatterChecker()
        c_trip.feed(0, b"x" * (MAX_CARRY_BYTES + 10))
        c_trip.finish(complete=True)
        s3 = c_trip.summary()
        c_trip.finish(complete=True)
        self.assertEqual(c_trip.summary(), s3)
        self.assertEqual(s3["violations"]["unterminated"]["count"], 1)

    def test_delay_histogram_and_negative_delays(self) -> None:
        base_ms = 1_700_000_000_000
        stream, spans = make_stream(100, base_unix_ms=base_ms)
        checker = ChatterChecker()
        for i, (off, length) in enumerate(spans):
            line_unix_ms = base_ms + i * 10
            # Delays are 1, 2, ..., 100 ms (all in 1 ms bucket range).
            checker.feed(off, stream[off : off + length], received_unix_ms=line_unix_ms + (i + 1))
        summary = checker.summary()
        self.assertTrue(summary["ok"], summary)
        self.assertEqual(
            summary["delay_ms"],
            {
                "count": 100,
                "negative_count": 0,
                "min": 1,
                "p50": 50,
                "p99": 99,
                "max": 100,
                "bucket_resolution": DELAY_BUCKET_RESOLUTION,
            },
        )

        # Coarser buckets, overflow, and negative delays (clock skew).
        stream2, spans2 = make_stream(6, base_unix_ms=base_ms)
        delays = [-12, -3, 15_050, 200_500, 3_700_000, 4_000_000]
        c2 = ChatterChecker()
        for i, ((off, length), d) in enumerate(zip(spans2, delays)):
            line_unix_ms = base_ms + i * 10
            c2.feed(off, stream2[off : off + length], received_unix_ms=line_unix_ms + d)
        d2 = c2.summary()["delay_ms"]
        self.assertEqual(d2["count"], 4)
        self.assertEqual(d2["negative_count"], 2)
        self.assertEqual(d2["min"], 15_050)
        self.assertEqual(d2["max"], 4_000_000)
        self.assertGreaterEqual(d2["p50"], d2["min"])
        self.assertLessEqual(d2["p50"], d2["p99"])
        self.assertLessEqual(d2["p99"], d2["max"])

    def test_bytes_after_a_gap_that_never_reach_a_newline_are_an_unterminated_tail(self) -> None:
        stream, spans = make_stream(6)
        cut = spans[3][0] + 5
        for tail, complete, violations in ((b"", True, 0), (b"half a line", True, 1), (b"half a line", False, 0)):
            checker = ChatterChecker()
            checker.feed(0, stream[: spans[2][0]])
            checker.gap(spans[2][0], cut)
            if tail:
                checker.feed(cut, tail)
            checker.finish(complete=complete)
            summary = checker.summary()
            self.assertEqual(summary["violations_total"], violations, summary)
            self.assertEqual(summary["unterminated_bytes"], len(tail))
            if violations:
                sample = summary["violations"]["unterminated"]["samples"][0]
                self.assertEqual((sample["offset"], sample["length"]), (cut, len(tail)))

        # A second gap after such bytes means they were not the end of the stream.
        checker = ChatterChecker()
        checker.feed(0, stream[: spans[2][0]])
        checker.gap(spans[2][0], cut)
        checker.feed(cut, b"half")
        checker.gap(cut + 4, spans[5][0])
        checker.feed(spans[5][0], stream[spans[5][0] :])
        checker.finish(complete=True)
        self.assertTrue(checker.summary()["ok"], checker.summary())

        # Also when that second gap runs to the end of the stream.
        checker = ChatterChecker()
        checker.feed(0, stream[: spans[2][0]])
        checker.gap(spans[2][0], cut)
        checker.feed(cut, b"half")
        checker.gap(cut + 4, len(stream))
        checker.finish(complete=True)
        self.assertTrue(checker.summary()["ok"], checker.summary())

    def test_checksum_field_must_be_eight_lower_case_hex_digits(self) -> None:
        stream, spans = make_stream(3)
        start, length = spans[1]
        line = stream[start : start + length]
        for damaged in (line[:-9] + line[-9:].upper(), line[:-2] + b"\n", line[:-9] + b"zzzzzzzz\n"):
            checker = ChatterChecker()
            checker.feed(0, stream[:start] + damaged)
            summary = checker.summary()
            self.assertEqual(summary["violations"]["parse_error"]["count"], 1, damaged)
            self.assertNotIn("checksum_mismatch", summary["violations"])

    def test_a_carried_line_is_bounded_when_its_newline_comes_in_a_later_run(self) -> None:
        for extra, kinds in ((0, {"parse_error"}), (1, {"parse_error"})):
            checker = ChatterChecker()
            checker.feed(0, b"x" * MAX_CARRY_BYTES)
            checker.feed(MAX_CARRY_BYTES, b"y" * extra + b"\n")
            summary = checker.summary()
            self.assertEqual(set(summary["violations"]), kinds)
            reason = summary["violations"]["parse_error"]["samples"][0].get("reason")
            self.assertEqual(reason == "carry_limit_exceeded", extra == 1, summary)

    def test_delay_buckets_are_exact_at_their_edges(self) -> None:
        for samples, p50, p99 in (
            ([9_999, 9_999, 9_999], 9_999, 9_999),
            ([10_050, 10_150, 10_250], 10_100, 10_200),
            ([99_950, 100_000, 100_999, 101_000], 100_000, 101_000),
            ([3_599_999, 3_600_000, 4_000_000], 3_600_000, 3_600_000),  # everything from an hour up is one bucket
        ):
            hist = _DelayHistogram()
            for value in samples:
                hist.add(value)
            self.assertEqual((hist.percentile(50), hist.percentile(99)), (p50, p99), samples)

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

    def test_cli_flags_and_exit_codes(self) -> None:
        script = os.path.join(os.path.dirname(__file__), "chatter_check.py")
        stream, spans = make_stream(25)
        slice_off = spans[4][0] + 7
        with tempfile.TemporaryDirectory() as tmpdir:
            good_path = os.path.join(tmpdir, "good.log")
            bad_path = os.path.join(tmpdir, "bad.log")
            unterm_path = os.path.join(tmpdir, "unterm.log")
            slice_path = os.path.join(tmpdir, "slice.log")
            with open(good_path, "wb") as fh:
                fh.write(stream)
            with open(bad_path, "wb") as fh:
                fh.write(stream + b"corrupt line\n")
            with open(unterm_path, "wb") as fh:
                fh.write(stream[:-5])
            with open(slice_path, "wb") as fh:
                fh.write(stream[slice_off:])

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

            res_unterm = subprocess.run(
                [sys.executable, script, unterm_path],
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(res_unterm.returncode, 1, res_unterm.stderr)
            parsed_unterm = json.loads(res_unterm.stdout.strip())
            self.assertEqual(parsed_unterm["violations"]["unterminated"]["count"], 1)

            res_slice = subprocess.run(
                [sys.executable, script, "--from-offset", str(slice_off), slice_path],
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(res_slice.returncode, 0, res_slice.stderr)
            parsed_slice = json.loads(res_slice.stdout.strip())
            self.assertTrue(parsed_slice["ok"], parsed_slice)
            self.assertEqual(parsed_slice["lines"], 20)

            # A file carries no offsets of its own, so the command line takes a number only.
            res_any = subprocess.run(
                [sys.executable, script, "--from-offset=any", good_path],
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(res_any.returncode, 2, res_any.stderr)

            res_invalid = subprocess.run(
                [sys.executable, script, "--from-offset", "-1", good_path],
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(res_invalid.returncode, 2)


if __name__ == "__main__":
    unittest.main()
