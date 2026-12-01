import importlib.util
from pathlib import Path
import unittest

spec = importlib.util.spec_from_file_location("rvisor_ci_queue_wait", Path(__file__).parents[1] / "modal/queue_wait.py")
queue_wait = importlib.util.module_from_spec(spec)
spec.loader.exec_module(queue_wait)


class QueueWait(unittest.TestCase):
    def test_waits_are_summarised_by_class_from_the_first_slot_each_job_was_given(self):
        log = ["Job 1: ordinary job waited 100 s for a slot", "Job 1: x86_64 VM sb-1, GitHub runner 7",
               "Job 2: merge queue job waited 30 s for a slot", "Job 1: ordinary job waited 900 s for a slot\n",
               "Job 3: ordinary job waited 300 s for a slot", "Job 4: ordinary job waited inf s for a slot",
               "2026-12-01T19:00:00Z Job 5: ordinary job waited 200 s for a slot  ", "reJob 6: ordinary job waited 1 s for a slot"]
        self.assertEqual(queue_wait.summarise(log), ["merge queue: 1 jobs, median 30 s, p90 30 s, max 30 s",
                                                     "ordinary: 3 jobs, median 200 s, p90 300 s, max 300 s"])

    def test_the_ninetieth_percentile_is_the_nearest_rank(self):
        log = [f"Job {n}: ordinary job waited {n * 10} s for a slot" for n in range(1, 11)]
        self.assertEqual(queue_wait.summarise(log), ["ordinary: 10 jobs, median 55 s, p90 90 s, max 100 s"])

    def test_a_log_without_slots_has_no_rows(self):
        self.assertEqual(queue_wait.summarise(["Keeping the last valid runner manifest: gone"]), [])


if __name__ == "__main__":
    unittest.main()
