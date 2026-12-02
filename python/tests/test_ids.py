"""The job id and worker id text codecs against the vectors shared with `rvisor-protocol`."""

from __future__ import annotations

import json
import unittest
from pathlib import Path

from rvisor.ids import format_job_id, format_worker_id, parse_job_id, parse_worker_id
from rvisor.types import SandboxInfo, WorkerInfo, validate_job_id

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


class WorkerIdTextVectors(unittest.TestCase):
    def test_every_accepted_worker_line_round_trips(self) -> None:
        seen = 0
        for kind, rest in _vector_lines():
            if kind != "worker":
                continue
            number_s, text_json = rest.split(" ", 1)
            number, text = int(number_s), json.loads(text_json)
            self.assertEqual(format_worker_id(number), text)
            self.assertEqual(parse_worker_id(text), number)
            seen += 1
        self.assertGreater(seen, 0)

    def test_every_refused_worker_line_is_refused(self) -> None:
        seen = 0
        for kind, rest in _vector_lines():
            if kind != "bad-worker":
                continue
            with self.assertRaises(ValueError, msg=rest):
                parse_worker_id(json.loads(rest))
            seen += 1
        self.assertGreater(seen, 0)

    def test_wrong_kind_and_overflow_are_named(self) -> None:
        with self.assertRaisesRegex(ValueError, r"expected a worker id \(worker-\.\.\.\), got a job id"):
            parse_worker_id("job-00000000000000cg")
        with self.assertRaisesRegex(ValueError, "worker id overflows 64 bits"):
            parse_worker_id("worker-g000000000000")
        for bad in (-1, 1 << 64):
            with self.assertRaises(ValueError):
                format_worker_id(bad)

    def test_a_response_carries_the_text_and_a_number_is_refused(self) -> None:
        text = "worker-fzzzzzzzzzzzz"
        sandbox = SandboxInfo.from_dict({"job_id": "job-00000000000000cg", "state": "running", "worker_id": text})
        self.assertEqual(sandbox.worker_id, text)
        self.assertEqual(sandbox.to_dict()["worker_id"], text)
        self.assertEqual(WorkerInfo.from_dict({"worker_id": text, "state": "ready"}).worker_id, text)
        for bad in (7, "7", "job-00000000000000cg"):
            with self.assertRaisesRegex(ValueError, "invalid worker_id"):
                SandboxInfo.from_dict({"job_id": "job-00000000000000cg", "state": "running", "worker_id": bad})
            with self.assertRaisesRegex(ValueError, "invalid worker_id"):
                WorkerInfo.from_dict({"worker_id": bad, "state": "ready"})


if __name__ == "__main__":
    unittest.main()
