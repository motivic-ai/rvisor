"""The job id text codec against the vectors shared with `rvisor-protocol`."""

from __future__ import annotations

import json
import unittest
from pathlib import Path

from rvisor.ids import format_job_id, parse_job_id
from rvisor.types import validate_job_id

_VECTORS = Path(__file__).resolve().parents[2] / "crates/rvisor-protocol/tests/data/id_text_vectors.txt"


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

    def test_wrong_kind_is_named_and_input_is_not_repeated(self) -> None:
        with self.assertRaisesRegex(ValueError, r"expected a job id \(job-\.\.\.\), got a worker id"):
            parse_job_id("worker-00000000000cg")
        with self.assertRaises(ValueError) as caught:
            validate_job_id("0:400")
        self.assertNotIn("0:400", str(caught.exception))
        self.assertEqual(validate_job_id("job-00000000000000cg"), "job-00000000000000cg")


if __name__ == "__main__":
    unittest.main()
