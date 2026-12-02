"""The job id text codec against the vectors shared with `rvisor-protocol`."""

from __future__ import annotations

import json
import unittest
from pathlib import Path

import dev_server

_VECTORS = Path(__file__).resolve().parents[1] / "crates/rvisor-protocol/tests/data/id_text_vectors.txt"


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
            self.assertEqual(dev_server._format_job_id(shard, seq), text)
            self.assertEqual(dev_server._parse_job_id(text), (shard, seq))
            seen += 1
        self.assertGreater(seen, 0)

    def test_every_refused_job_line_is_refused(self) -> None:
        seen = 0
        for kind, rest in _vector_lines():
            if kind != "bad-job":
                continue
            self.assertIsNone(dev_server._parse_job_id(json.loads(rest)), rest)
            seen += 1
        self.assertGreater(seen, 0)

    def test_old_colon_form_and_a_worker_id_are_refused(self) -> None:
        for text in ("0:400", "worker-00000000000cg"):
            self.assertIsNone(dev_server._parse_job_id(text), text)

    def test_detail_route_refuses_the_old_colon_form(self) -> None:
        dataset = dev_server.SyntheticDataset(4, churn_rate=0.0, seed=1, shard_count=1)
        status, _ = dataset.render_sandbox_detail_json("0:1")
        self.assertEqual(status, 400)

    def test_every_accepted_worker_line_is_written(self) -> None:
        seen = 0
        for kind, rest in _vector_lines():
            if kind != "worker":
                continue
            number_s, text_json = rest.split(" ", 1)
            self.assertEqual(dev_server._format_worker_id(int(number_s)), json.loads(text_json))
            seen += 1
        self.assertGreater(seen, 0)

    def test_responses_carry_worker_ids_as_text(self) -> None:
        dataset = dev_server.SyntheticDataset(64, churn_rate=0.0, seed=1, shard_count=1)
        workers = json.loads(dataset.render_workers_json())["workers"]
        texts = {dev_server._format_worker_id(n) for n in range(1, len(workers) + 1)}
        self.assertEqual({w["worker_id"] for w in workers}, texts)
        placed = [
            json.loads(item.json_frag)["worker_id"] for item in dataset._items if item.worker_id != 0
        ]
        self.assertGreater(len(placed), 0)
        self.assertLessEqual(set(placed), texts)


if __name__ == "__main__":
    unittest.main()
