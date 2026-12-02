"""The job id text codec against the vectors shared with `rvisor-protocol`."""

from __future__ import annotations

import json
import unittest
from pathlib import Path

import sys

_THIS_DIR = Path(__file__).resolve().parent
if str(_THIS_DIR) not in sys.path:
    sys.path.insert(0, str(_THIS_DIR))

from job_ids import format_job_id, parse_job_id  # noqa: E402

_VECTORS = Path(__file__).resolve().parents[3] / "crates/rvisor-protocol/tests/data/id_text_vectors.txt"


def _vector_lines() -> list[tuple[str, str]]:
    out = []
    for line in _VECTORS.read_text(encoding="ascii").splitlines():
        if line and not line.startswith("#"):
            kind, _, rest = line.partition(" ")
            out.append((kind, rest))
    return out


class JobIdTextVectors(unittest.TestCase):
    def test_every_accepted_job_line_round_trips(self) -> None:
        seen = 0
        for kind, rest in _vector_lines():
            if kind != "job":
                continue
            shard_s, seq_s, text_json = rest.split(" ", 2)
            shard, seq, text = int(shard_s), int(seq_s), json.loads(text_json)
            self.assertEqual(format_job_id(shard, seq), text)
            self.assertEqual(parse_job_id(text), (shard, seq))
            seen += 1
        self.assertGreater(seen, 0)

    def test_every_refused_job_line_is_refused(self) -> None:
        seen = 0
        for kind, rest in _vector_lines():
            if kind != "bad-job":
                continue
            with self.assertRaises(ValueError, msg=rest):
                parse_job_id(json.loads(rest))
            seen += 1
        self.assertGreater(seen, 0)

    def test_old_colon_form_and_a_worker_id_are_refused(self) -> None:
        for text in ("0:400", "worker-00000000000cg"):
            with self.assertRaises(ValueError, msg=text):
                parse_job_id(text)


if __name__ == "__main__":
    unittest.main()
