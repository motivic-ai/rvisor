import importlib.util
import math
import threading
import time
import os
import tempfile
from pathlib import Path
import subprocess
import sys
import unittest
from unittest.mock import Mock, patch

spec = importlib.util.spec_from_file_location("rvisor_ci_runners", Path(__file__).parents[1] / "modal/runners.py")
runners = importlib.util.module_from_spec(spec)
modal = Mock()
for name in ("ConnectionError", "TimeoutError", "ServiceError", "InternalError", "NotFoundError", "AlreadyExistsError"):
    setattr(modal.exception, name, type(name, (Exception,), {}))
with patch.dict(sys.modules, {"modal": modal}):
    spec.loader.exec_module(runners)


def clock():
    now = [0.0]
    return patch.multiple("time", sleep=lambda seconds: now.__setitem__(0, now[0] + seconds), monotonic=lambda: now[0])


class ModalPilot(unittest.TestCase):
    def test_lost_shard_claim_and_delivery_do_not_relaunch_or_terminate_the_jit(self):
        sb = Mock()
        sb.poll.return_value = None
        sb.exec.return_value.wait.return_value = 0
        live, bench, pool = Mock(), Mock(), Mock()
        lost = modal.exception.TimeoutError("lost acknowledgement")
        live.offer.return_value = ("1" * 40, b"workflow")
        live.claim.side_effect = [lost, True]
        live.deliver.side_effect = [lost, None]
        future = pool.submit.return_value
        future.done.return_value = True
        future.result.return_value = "checked coverage"
        running = {"status":"in_progress","runner_id":22}
        api = Mock(side_effect=[running, running, running, {"status":"completed"}, None])
        config = {"runner":{"id":22}, "encoded_jit_config":"single"}
        with patch.dict(sys.modules, {"live_shards":live,"shard_bench":bench}), \
             patch.object(runners,"ThreadPoolExecutor",return_value=pool), \
             patch.object(runners,"register",return_value=config), patch.object(runners,"gh",api), \
             patch.object(runners,"vm",return_value=sb), patch.object(runners.modal.Image,"from_id"), clock():
            runners.provision("org/repo", None, {"arm64":{"filesystem":"im-fs"}}, self.jobs[0],
                              "arm64", self.jobs[0]["labels"][0], shards=True)
        self.assertEqual(live.claim.call_count,2)
        pool.submit.assert_called_once()
        self.assertEqual(live.deliver.call_count,2)
        self.assertEqual(live.deliver.call_args_list[0],live.deliver.call_args_list[1])
        self.assertEqual(live.deliver.call_args.args[1:3],("passed","checked coverage"))
        sb.terminate.assert_called_once()

    def test_reattachment_retries_the_interrupted_native_result(self):
        sb = Mock()
        sb.poll.return_value = None
        sb.exec.return_value.wait.return_value = 0
        live = Mock()
        live.deliver.side_effect = [modal.exception.TimeoutError("lost native result"), None]
        running = {"status":"in_progress","runner_id":22}
        api = Mock(side_effect=[running, running, {"status":"completed"}, None])
        job = {**self.jobs[0], **running}
        with patch.dict(sys.modules, {"live_shards":live,"shard_bench":Mock()}), \
             patch.object(runners,"gh",api), patch.object(runners.modal.Sandbox,"from_name",return_value=sb), \
             clock():
            runners.provision("org/repo", Mock(), {"arm64":{"filesystem":"im-fs"}}, job, "arm64",
                              job["labels"][0], shards=True)
        self.assertEqual(live.deliver.call_count,2)
        self.assertEqual(live.deliver.call_args.args[1],"native")
        live.offer.assert_not_called()
        live.execute.assert_not_called()

    def test_an_assigned_job_is_read_from_github_every_twenty_seconds_during_a_shard_handoff(self):
        sb = Mock()
        sb.poll.return_value = None
        sb.exec.return_value.wait.return_value = 0
        live, pool = Mock(), Mock()
        live.offer.return_value = ("1" * 40, b"workflow")
        live.claim.return_value = True
        future = pool.submit.return_value
        future.done.side_effect = [False] * 10 + [True]
        future.result.return_value = "checked coverage"
        running = {"status":"in_progress","runner_id":22}
        api = Mock(side_effect=[running, running, {"status":"completed"}, None])
        config = {"runner":{"id":22}, "encoded_jit_config":"single"}
        with patch.dict(sys.modules, {"live_shards":live,"shard_bench":Mock()}), \
             patch.object(runners,"ThreadPoolExecutor",return_value=pool), \
             patch.object(runners,"register",return_value=config), patch.object(runners,"gh",api), \
             patch.object(runners,"vm",return_value=sb), patch.object(runners.modal.Image,"from_id"), clock():
            runners.provision("org/repo", None, {"arm64":{"filesystem":"im-fs"}}, self.jobs[0],
                              "arm64", self.jobs[0]["labels"][0], shards=True)
        self.assertEqual(future.done.call_count,11)
        self.assertEqual(live.deliver.call_args.args[1:3],("passed","checked coverage"))
        self.assertEqual(api.call_count,4)  # the job at 0, 21 and 50 simulated seconds, then the runner

    def test_reads_of_assigned_jobs_stay_inside_the_hourly_budget_however_many_run(self):
        self.addCleanup(setattr, runners, "serving", 0)
        for serving, interval in ((0, 20), (8, 20), (9, 22.5), (36, 90), (256, 640)):
            runners.serving = serving
            self.assertEqual(runners.assigned_read_interval(), interval)
            if serving > 8:
                self.assertEqual(serving * 3600 / interval, runners.ASSIGNED_READS_PER_HOUR)

        def reads(serving, later=None):
            # One job that GitHub shows running for 300 simulated seconds; from 100 s on serve() holds `later` jobs.
            runners.serving = serving
            sb, now, at = Mock(), [0.0], []
            sb.poll.return_value = None
            sb.exec.return_value.wait.return_value = 0

            def api(path, *args, **kwargs):
                if "/runners/" in path:
                    return None
                at.append(now[0])
                if later is not None and now[0] >= 100:
                    runners.serving = later
                return {"status": "in_progress" if now[0] < 300 else "completed", "runner_id": 22}

            with patch.object(runners, "register", return_value={"runner": {"id": 22}, "encoded_jit_config": "single"}), \
                 patch.object(runners, "gh", api), patch.object(runners, "vm", return_value=sb), \
                 patch.object(runners.modal.Image, "from_id"), patch("builtins.print"), \
                 patch.multiple("time", sleep=lambda seconds: now.__setitem__(0, now[0] + seconds), monotonic=lambda: now[0]):
                runners.provision("org/repo", None, {"arm64": "im-fs"}, self.jobs[0], "arm64", self.jobs[0]["labels"][0])
            sb.terminate.assert_called_once()
            return at

        self.assertEqual(reads(8), [float(second) for second in range(0, 301, 20)])
        self.assertEqual(reads(36), [0.0, 100.0, 200.0, 300.0])  # due at 90 s, seen by the 20-second loop
        self.assertEqual(reads(36, later=8), [0.0] + [float(second) for second in range(100, 301, 20)])

    def decide(self, offers, held=0.0, limit=60, published=None, reattached=False, vm=None):
        # One job whose shard decision meets `offers`, seen `held` seconds after its assignment.
        sb, live, pool, now, nap = Mock(), Mock(), Mock(), [0.0], time.sleep
        sb.poll.return_value = None
        sb.exec.return_value.wait.return_value = 0
        sb.exec.side_effect = vm
        live.STATE = "/run/rvisor-ci/shards"
        live.offer.side_effect = offers
        live.publish_offer.side_effect = published
        live.claim.return_value = False
        running = {"status": "in_progress", "runner_id": 22}
        age = Mock(return_value=held)

        def released():
            return [call.args for call in sb.exec.call_args_list if "/run/rvisor-ci/assigned" in " ".join(call.args)]

        def api(path, *args, **kwargs):
            return None if "/runners/" in path else {"status": "completed"} if released() else running

        def sleep(seconds):
            now[0] += seconds
            nap(0.002)

        job = {**self.jobs[0], **running} if reattached else self.jobs[0]
        with patch.dict(sys.modules, {"live_shards": live, "shard_bench": Mock()}), \
             patch.object(runners, "ThreadPoolExecutor", return_value=pool), \
             patch.object(runners, "register", return_value={"runner": {"id": 22}, "encoded_jit_config": "single"}), \
             patch.object(runners, "gh", api), patch.object(runners, "vm", return_value=sb), \
             patch.object(runners.modal.Sandbox, "from_name", return_value=sb), \
             patch.object(runners.modal.Image, "from_id"), patch("builtins.print") as said, \
             patch.object(runners, "waited", age), patch.object(runners, "RELEASE_LIMIT", limit), \
             patch.multiple("time", sleep=sleep, monotonic=lambda: now[0]):
            runners.provision("org/repo", Mock(), {"arm64": {"filesystem": "im-fs"}}, job, "arm64", job["labels"][0], shards=True)
        self.assertEqual({call.args[2] for call in age.call_args_list}, {"started_at"})
        return live, [call.args[0] for call in said.call_args_list], released()

    PLAIN = [("touch", "/run/rvisor-ci/assigned")]
    WITHDRAWN = [("sh", "-c", 'rm -f "$1/offer"; touch /run/rvisor-ci/assigned', "sh", "/run/rvisor-ci/shards")]

    def test_a_shard_decision_that_does_not_come_back_gives_way_to_the_native_path(self):
        stuck = threading.Event()
        self.addCleanup(stuck.set)
        live, said, released = self.decide(lambda *args: stuck.wait(10) and ("1" * 40, b"workflow"), limit=0.2)
        self.assertIn("Job 81: native workflow, no shard decision in time", said)
        self.assertIn("Job 81: released 0 s after assignment", said)
        self.assertEqual(released, self.WITHDRAWN)
        live.claim.assert_not_called()
        stuck.set()
        time.sleep(0.1)
        live.publish_offer.assert_not_called()  # a decision that arrives after the release offers nothing

    def test_a_shard_decision_that_keeps_failing_is_retried_only_until_the_limit(self):
        live, said, released = self.decide(runners.GitHubUnavailable("GitHub timed out"), limit=0.8)
        self.assertIn("Job 81: retrying shard preflight: GitHub timed out", said)
        self.assertIn("Job 81: native workflow, no shard decision in time", said)
        self.assertEqual(released, self.WITHDRAWN)
        time.sleep(0.1)
        self.assertEqual(live.offer.call_count, 1)  # the retries end with the wait

    def test_a_shard_decision_that_is_only_briefly_late_is_still_taken(self):
        live, said, released = self.decide([runners.GitHubUnavailable("GitHub timed out"), ("1" * 40, b"workflow")], held=7.4)
        self.assertEqual(live.offer.call_count, 2)
        live.publish_offer.assert_called_once()
        self.assertEqual(live.publish_offer.call_args.args[1:], ("1" * 40, True))
        self.assertIn("Job 81: released 7 s after assignment", said)
        self.assertFalse(any("native workflow" in line for line in said))
        self.assertEqual(released, self.PLAIN)
        self.assertTrue(live.claim.called)

    def test_a_job_first_seen_after_the_limit_is_released_without_asking_for_a_decision(self):
        live, said, released = self.decide([("1" * 40, b"workflow")], held=61)
        live.offer.assert_not_called()
        self.assertIn("Job 81: native workflow, first seen over 60 s after assignment", said)
        self.assertEqual(released, self.WITHDRAWN)

    def test_an_assignment_github_gives_no_time_for_counts_from_when_it_is_seen(self):
        live, said, released = self.decide([("1" * 40, b"workflow")], held=math.inf)
        self.assertTrue(live.claim.called)
        self.assertIn("Job 81: released after an assignment of unknown time", said)

    def test_a_decision_that_fails_for_good_is_not_retried_and_a_failed_offer_is_not_kept(self):
        live, said, released = self.decide([ValueError("odd run")])
        self.assertEqual(live.offer.call_count, 1)
        self.assertIn("Job 81: native workflow after shard preflight: odd run", said)
        self.assertEqual(released, self.WITHDRAWN)
        live, said, released = self.decide([("1" * 40, b"workflow"), None],
                                           published=[modal.exception.TimeoutError("no reply")])
        self.assertEqual(live.offer.call_count, 2)
        self.assertEqual(released, self.WITHDRAWN)
        live.claim.assert_not_called()

    def test_a_reattached_job_is_asked_again_however_old_its_assignment(self):
        answered = Mock()
        answered.wait.return_value = 0
        live, said, released = self.decide([], held=900, reattached=True,
                                           vm=[modal.exception.TimeoutError("no reply"), answered, answered, answered])
        self.assertIn("Job 81: retrying shard preflight: no reply", said)
        live.offer.assert_not_called()
        self.assertEqual(live.deliver.call_args.args[1], "native")
        self.assertEqual(released, self.PLAIN)

    def test_a_reattached_job_can_still_be_offered_shards_after_its_release(self):
        probe, answered = Mock(), Mock()
        probe.wait.return_value, answered.wait.return_value = 1, 0
        live, said, released = self.decide([("1" * 40, b"workflow")], held=900, reattached=True,
                                           vm=lambda *args, **kwargs: probe if "readlink" in " ".join(args) else answered)
        self.assertEqual(live.publish_offer.call_args.args[1:], ("1" * 40, False))
        self.assertEqual(released, self.PLAIN)

    def test_an_assignment_dated_ahead_of_this_clock_gets_the_whole_limit_and_no_more(self):
        with patch.object(runners, "within", wraps=runners.within) as bounded:
            live, said, released = self.decide([("1" * 40, b"workflow")], held=-5)
        self.assertEqual(bounded.call_args_list[0].args[0], 60)
        self.assertIn("Job 81: released 0 s after assignment", said)

    def test_a_decision_that_fails_after_the_job_was_released_says_nothing(self):
        stuck = threading.Event()
        self.addCleanup(stuck.set)

        def offer(*args):
            stuck.wait(10)
            raise runners.GitHubUnavailable("GitHub timed out")

        before = set(threading.enumerate())
        with patch("builtins.print") as late:
            live, said, released = self.decide(offer, limit=0.2)
            self.assertEqual(released, self.WITHDRAWN)
            stuck.set()
            for thread in set(threading.enumerate()) - before:
                thread.join(5)
        late.assert_not_called()

    def test_a_release_the_vm_never_answers_fails_the_attempt_instead_of_holding_it(self):
        stuck, answered, silent = threading.Event(), Mock(), Mock()
        self.addCleanup(stuck.set)
        answered.wait.return_value = 0
        silent.wait.side_effect = lambda: stuck.wait(10)
        with patch.object(runners, "RELEASE_ANSWER_LIMIT", 0.1), self.assertRaisesRegex(runners.NoAnswer, "no answer in 0 s"):
            self.decide([None], vm=lambda *args, **kwargs: silent if "/run/rvisor-ci/assigned" in " ".join(args) else answered)

    def test_a_bounded_call_gives_its_answer_or_its_error_or_runs_out(self):
        self.assertEqual(runners.within(5, lambda: 7), 7)
        with self.assertRaisesRegex(KeyError, "odd"):
            runners.within(5, lambda: {}["odd"])
        stuck = threading.Event()
        self.addCleanup(stuck.set)
        with self.assertRaisesRegex(runners.NoAnswer, "no answer in 0 s"):
            runners.within(0.05, stuck.wait)

    def test_a_wait_is_counted_from_the_time_asked_for(self):
        job = {"created_at": "2026-12-01T20:00:00Z", "started_at": "2026-12-01T20:00:40Z"}
        self.assertEqual(runners.waited(job, 1_796_155_260), 60)
        self.assertEqual(runners.waited(job, 1_796_155_260, "started_at"), 20)
        self.assertEqual(runners.waited({"started_at": None}, 0, "started_at"), math.inf)

    def test_a_vm_that_exits_is_looked_up_at_once_inside_the_twenty_seconds(self):
        sandbox = Mock()
        sandbox.poll.side_effect = [None, 137]
        sandbox.exec.return_value.wait.return_value = 0
        running = {"status":"in_progress","runner_id":22}
        api = Mock(side_effect=[running, running, {"busy":True}])
        with patch.object(runners,"register",return_value={"runner":{"id":22},"encoded_jit_config":"once"}), \
             patch.object(runners,"gh",api), patch.object(runners,"vm",return_value=sandbox), \
             patch("time.sleep"), patch("time.monotonic", return_value=7):
            with self.assertRaisesRegex(RuntimeError, "exited with status 137"):
                runners.provision("org/repo", None, {"arm64":"im-abc"}, self.jobs[0], "arm64", self.jobs[0]["labels"][0])
        self.assertEqual(api.call_count,3)

    def refusal(self, stderr, *replies):
        self.addCleanup(setattr, runners, "resume_at", 0.0)
        runners.resume_at = 0.0
        refused = subprocess.CompletedProcess([], 1, "", stderr)
        return patch("subprocess.run", side_effect=[refused, *replies])

    def test_a_refused_call_is_not_repeated_before_the_quota_resets(self):
        spent = subprocess.CompletedProcess([], 0, '{"resources":{"core":{"remaining":0,"reset":2000}}}', "")
        answer = subprocess.CompletedProcess([], 0, '{"id":9}', "")
        with self.refusal("gh: API rate limit exceeded for user ID 1 (HTTP 403)", spent, answer) as invoke, \
             patch("time.time", return_value=1000), patch("time.monotonic") as tick:
            tick.return_value = 50
            with self.assertRaisesRegex(runners.GitHubUnavailable, "rate limit exceeded"):
                runners.gh("repos/org/repo")
            self.assertEqual(invoke.call_args.args[0][1:], ["api", "rate_limit"])
            tick.return_value = 1049
            with self.assertRaisesRegex(runners.GitHubUnavailable, "rate limited for another 1 s"):
                runners.gh("repos/org/repo")
            self.assertEqual(invoke.call_count, 2)
            tick.return_value = 1050
            self.assertEqual(runners.gh("repos/org/repo"), {"id": 9})

    def test_the_pause_after_a_refusal_is_bounded_whatever_github_reports(self):
        def core(remaining, reset):
            return subprocess.CompletedProcess([], 0, '{"resources":{"core":{"remaining":%s,"reset":%s}}}' % (remaining, reset), "")
        limited = "gh: You have exceeded a secondary rate limit (HTTP 403)"
        for stderr, reply, pause in (
                (limited, core(40, 5000), 60), (limited, core(0, 1000), 5), (limited, core(0, 990), 5),
                (limited, core(0, 1000 + 86400), 3700), (limited, core(0, "1e999"), 60), (limited, core(0, "1" + "0" * 400), 60),
                (limited, core(0, '"soon"'), 60), (limited, subprocess.CompletedProcess([], 1, "", "gh: HTTP 403"), 60),
                (limited, subprocess.TimeoutExpired("gh", 30), 60), (limited, OSError("no gh"), 60),
                ("gh: Too Many Requests (HTTP 429)", core(40, 5000), 60)):
            with self.subTest(stderr=stderr, reply=reply), self.refusal(stderr, reply), \
                    patch("time.time", return_value=1000), patch("time.monotonic", return_value=50):
                with self.assertRaises(runners.GitHubUnavailable):
                    runners.gh("repos/org/repo")
                self.assertEqual(runners.resume_at, 50 + pause)

    def test_threads_refused_together_ask_for_the_reset_once_however_slow_the_answer(self):
        spent = subprocess.CompletedProcess([], 0, '{"resources":{"core":{"remaining":0,"reset":1002}}}', "")
        refused = subprocess.CompletedProcess([], 1, "", "gh: API rate limit exceeded (HTTP 403)")
        self.addCleanup(setattr, runners, "resume_at", 0.0)
        runners.resume_at = 0.0
        past_the_gate = runners.threading.Barrier(9, timeout=10)
        now = [50.0]
        asked = []
        def run(command, **kwargs):
            if command[1:] == ["api", "rate_limit"]:
                asked.append(command)
                now[0] += 30  # longer than the pause it reports
                return spent
            past_the_gate.wait()
            return refused
        with patch("subprocess.run", side_effect=run), patch("time.time", return_value=1000), \
             patch("time.monotonic", side_effect=lambda: now[0]), runners.ThreadPoolExecutor(9) as pool:
            calls = [pool.submit(runners.gh, "repos/org/repo") for _ in range(9)]
            errors = [call.exception(timeout=20) for call in calls]
        self.assertEqual([type(error) for error in errors], [runners.GitHubUnavailable] * 9)
        self.assertEqual(len(asked), 1)
        self.assertEqual(runners.resume_at, 85)

    def test_a_server_error_does_not_pause_other_calls(self):
        self.addCleanup(setattr, runners, "resume_at", 0.0)
        runners.resume_at = 0.0
        failed = subprocess.CompletedProcess([], 1, "", "gh: Bad Gateway (HTTP 502)")
        with patch("subprocess.run", return_value=failed) as invoke:
            for _ in range(2):
                with self.assertRaises(runners.GitHubUnavailable):
                    runners.gh("repos/org/repo")
        self.assertEqual(invoke.call_count, 2)
        self.assertEqual(runners.resume_at, 0.0)

    def test_refresh_uses_only_complete_valid_manifests_for_new_jobs(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "images.json"
            first = {a:"im-first" for a in runners.ARCHES}
            second = {a:"im-second" for a in runners.ARCHES}
            runners.write_manifest(path, first)
            stamp, in_flight = runners.load_images(path)
            self.assertIs(runners.refresh_images(path, stamp, in_flight)[1], in_flight)
            path.write_text('{"arm64":null}')
            os.utime(path, ns=(stamp+1,stamp+1))
            self.assertEqual(runners.refresh_images(path, stamp, in_flight), (stamp, first))
            runners.write_manifest(path, second)
            os.utime(path, ns=(stamp+2,stamp+2))
            self.assertEqual(runners.refresh_images(path, stamp, in_flight), (stamp+2, second))
            self.assertEqual(in_flight, first)

    def setUp(self):
        runners.serving = 0
        self.run = {"id": 11, "run_attempt": 2, "workflow_id": 9, "status": "queued", "event": "pull_request",
                    "head_sha": "current", "pull_requests": [{"number": 7}]}
        self.pr = {"head": {"sha": "current"}, "base": {"repo": {"full_name": "org/repo"}},
                   "state": "open", "labels": []}
        self.jobs = [{"id": 81, "name": "Linux (arm64)", "status": "queued", "labels": ["rvisor-modal-11-2-arm64"]}]
        self.routes = {
            "repos/org/repo/actions/runs/11": self.run,
            "repos/org/repo/actions/variables/RVISOR_CI_PROVIDER": None,
            "repos/org/repo/actions/runs/11/attempts/2/jobs?per_page=100": {"jobs": self.jobs, "total_count": 1},
            "repos/org/repo/pulls/7": self.pr,
            "repos/org/repo/actions/workflows/9/runs?per_page=100&page=1": {"workflow_runs": []},
        }

    def select(self):
        with patch.object(runners, "gh", side_effect=lambda path, **kw: self.routes[path]):
            return [j["id"] for j, _, _ in runners.queued("org/repo", 11, 9)[0]]

    def test_pending_workflow_with_two_queued_jobs_and_main_with_no_jobs(self):
        self.run["status"] = "pending"
        self.pr["labels"] = [{"name":"ci:modal"}]
        self.jobs.append({"id":82, "name":"Linux (x86_64)", "status":"queued",
                          "labels":["rvisor-modal-11-2-x86_64"]})
        self.routes["repos/org/repo/actions/runs/11/attempts/2/jobs?per_page=100"]["total_count"] = 2
        main = dict(self.run, id=12, event="push", head_branch="main")
        self.routes["repos/org/repo/actions/runs/12/attempts/2/jobs?per_page=100"] = {"total_count":0, "jobs":[]}
        prefix = "repos/org/repo/actions/workflows/9/runs?"
        for status, runs in (("pending",[self.run,main]),("queued",[]),("in_progress",[])):
            self.routes[prefix + f"status={status}&per_page=100&page=1"] = {"workflow_runs":runs}
        def global_jobs():
            return sorted(j["id"] for j, _, _ in runners.queued("org/repo",None,9)[0])
        with patch.object(runners, "gh", side_effect=lambda path, **kw:self.routes[path]):
            self.assertEqual(global_jobs(),[81,82])
            self.pr["labels"] = []
            self.assertEqual(global_jobs(),[])
            self.routes["repos/org/repo/actions/variables/RVISOR_CI_PROVIDER"] = {"value":"modal"}
            self.jobs[0]["status"]="waiting"
            self.jobs[1]["status"]="completed"
            self.assertEqual(global_jobs(),[])

    def test_global_scan_queries_each_run_once_even_across_status_and_attempt_races(self):
        self.pr["labels"] = [{"name":"ci:modal"}]
        prefix = "repos/org/repo/actions/workflows/9/runs?"
        for status, attempt in (("pending",2),("queued",2),("in_progress",1)):
            self.routes[prefix + f"status={status}&per_page=100&page=1"] = {
                "workflow_runs":[dict(self.run,status=status,run_attempt=attempt)]}
        with patch.object(runners,"gh",side_effect=lambda path, **kw:self.routes[path]) as api:
            jobs,_=runners.queued("org/repo",None,9)
        self.assertEqual([j["id"] for j, _, _ in jobs],[81])
        self.assertEqual([c.args[0] for c in api.call_args_list if "/attempts/" in c.args[0]],
                         ["repos/org/repo/actions/runs/11/attempts/2/jobs?per_page=100"])

    def test_global_scan_reads_a_settled_run_once_until_one_of_its_jobs_ends(self):
        self.routes["repos/org/repo/actions/variables/RVISOR_CI_PROVIDER"] = {"value":"modal"}
        self.jobs.append({"id":82, "name":"Linux (x86_64)", "status":"waiting", "labels":["rvisor-modal-11-2-x86_64"]})
        listing = "repos/org/repo/actions/runs/11/attempts/2/jobs?per_page=100"
        self.routes[listing]["total_count"] = 2
        prefix = "repos/org/repo/actions/workflows/9/runs?"
        for status, runs in (("pending",[]),("queued",[self.run]),("in_progress",[])):
            self.routes[prefix + f"status={status}&per_page=100&page=1"] = {"workflow_runs":runs}
        seen = {}
        with patch.object(runners,"gh",side_effect=lambda path, **kw:self.routes[path]) as api:
            def scan():
                before = sum(c.args[0] == listing for c in api.call_args_list)
                found = sorted(j["id"] for j, _, _ in runners.queued("org/repo",None,9,seen)[0])
                return found, sum(c.args[0] == listing for c in api.call_args_list) - before
            self.assertEqual(scan(),([81],1))
            self.assertEqual(scan(),([81],1))  # x86_64 is still behind the gate
            self.jobs[1]["status"] = "queued"
            self.assertEqual(scan(),([81,82],1))
            self.assertEqual(scan(),([81,82],0))
            self.routes["repos/org/repo/actions/variables/RVISOR_CI_PROVIDER"] = None
            self.assertEqual(scan(),([],0))  # a kept listing is authorized afresh on every scan
            self.pr["labels"] = [{"name":"ci:modal"}]
            self.assertEqual(scan(),([81,82],0))
            self.pr["head"]["sha"] = "different"
            self.assertEqual(scan(),([],0))
            self.routes["repos/org/repo/actions/variables/RVISOR_CI_PROVIDER"] = {"value":"modal"}
            self.routes[listing] = {"total_count":2, "jobs":[dict(self.jobs[0],status="completed"), self.jobs[1]]}
            self.assertEqual(scan(),([81,82],0))
            del seen["rvisor-modal-11-2"]  # serve() drops the entry when the job's runner is done
            self.assertEqual(scan(),([82],1))
            self.routes[prefix + "status=queued&per_page=100&page=1"] = {"workflow_runs":[]}
            self.assertEqual(scan(),([],0))
            self.assertEqual(seen,{})

    def test_a_waiting_run_that_only_the_plain_listing_holds_gets_its_runner(self):
        self.addCleanup(setattr, runners, "serving", 0)
        self.routes["repos/org/repo/actions/variables/RVISOR_CI_PROVIDER"] = {"value":"modal"}
        self.routes["repos/org/repo/actions/workflows/ci.yml"] = {"id":9}
        self.jobs.append({"id":82, "name":"Linux (x86_64)", "status":"queued", "labels":["rvisor-modal-11-2-x86_64"]})
        self.routes["repos/org/repo/actions/runs/11/attempts/2/jobs?per_page=100"]["total_count"] = 2
        prefix = "repos/org/repo/actions/workflows/9/runs?"
        for status in runners.ACTIVE:
            self.routes[prefix + f"status={status}&per_page=100&page=1"] = {"workflow_runs":[]}
        ended = dict(self.run, id=12, status="completed")
        held = dict(self.run, id=13, status="waiting")
        self.routes[prefix + "per_page=100&page=1"] = {"workflow_runs":[ended, self.run, held] + [ended]*97}
        api = Mock(side_effect=lambda path, **kw: self.routes[path])
        future = Mock()
        future.done.return_value = False
        pool = Mock()
        pool.__enter__ = Mock(return_value=pool)
        pool.__exit__ = Mock(return_value=False)
        pool.submit.return_value = future
        args = Mock(repo="org/repo", run=None, heartbeat=False, restore="filesystem", max_runners=3, shards=False)
        with patch.object(runners,"gh",api), patch.object(runners,"load_images",return_value=(1,{})), \
             patch.object(runners,"refresh_images",return_value=(1,{})), patch.object(runners,"ThreadPoolExecutor",return_value=pool), \
             patch("time.sleep",side_effect=[None, KeyboardInterrupt]), patch("builtins.print"):
            with self.assertRaises(KeyboardInterrupt):
                runners.serve(args, None)
        self.assertEqual(sorted(call.args[4]["id"] for call in pool.submit.call_args_list), [81, 82])
        self.assertEqual(runners.serving, 2)  # what the second scan found held
        asked = [call.args[0] for call in api.call_args_list]
        # Two scans: each asks the four listings once and, with a run to look at, the routing variable;
        # the run's jobs are read in the first and kept.
        self.assertEqual(sorted(path for path in asked if path.startswith(prefix)),
                         sorted([prefix + f"status={status}&per_page=100&page=1" for status in runners.ACTIVE]*2
                                + [prefix + "per_page=100&page=1"]*2))
        self.assertEqual([path for path in asked if "/attempts/" in path],
                         ["repos/org/repo/actions/runs/11/attempts/2/jobs?per_page=100"])
        self.assertEqual(len(asked), 1 + 8 + 2 + 1)

    def test_an_older_or_completed_attempt_on_the_plain_listing_leaves_the_listed_one_and_a_newer_active_one_replaces_it(self):
        self.pr["labels"] = [{"name":"ci:modal"}]
        prefix = "repos/org/repo/actions/workflows/9/runs?"
        for status, runs in (("pending",[]),("queued",[self.run]),("in_progress",[])):
            self.routes[prefix + f"status={status}&per_page=100&page=1"] = {"workflow_runs":runs}
        self.routes[prefix + "per_page=100&page=1"] = {"workflow_runs":[
            dict(self.run, run_attempt=1), dict(self.run, status="completed", run_attempt=3)]}
        with patch.object(runners,"gh",side_effect=lambda path, **kw:self.routes[path]) as api:
            jobs,_=runners.queued("org/repo",None,9)
        self.assertEqual([j["id"] for j, _, _ in jobs],[81])
        self.assertEqual([c.args[0] for c in api.call_args_list if "/attempts/" in c.args[0]],
                         ["repos/org/repo/actions/runs/11/attempts/2/jobs?per_page=100"])
        self.routes[prefix + "per_page=100&page=1"] = {"workflow_runs":[dict(self.run, status="in_progress", run_attempt=3)]}
        rerun = dict(self.jobs[0], id=91, labels=["rvisor-modal-11-3-arm64"])
        self.routes["repos/org/repo/actions/runs/11/attempts/3/jobs?per_page=100"] = {"jobs":[rerun], "total_count":1}
        with patch.object(runners,"gh",side_effect=lambda path, **kw:self.routes[path]) as api:
            jobs,_=runners.queued("org/repo",None,9)
        self.assertEqual([j["id"] for j, _, _ in jobs],[91])
        self.assertEqual([c.args[0] for c in api.call_args_list if "/attempts/" in c.args[0]],
                         ["repos/org/repo/actions/runs/11/attempts/3/jobs?per_page=100"])

    def serve(self, scan, future=None, heartbeat=None, api=None):
        args = Mock(repo="org/repo", run=None, heartbeat=heartbeat is not None, restore="filesystem", max_runners=2, shards=False)
        args.images.stat.return_value.st_mtime_ns = 1
        pool = Mock()
        pool.__enter__ = Mock(return_value=pool)
        pool.__exit__ = Mock(return_value=False)
        pool.submit.return_value = future
        beat = Mock()
        beat.CoordinatorHeartbeat.return_value = heartbeat
        # The loop under test never returns: a scan ends it, and the sleeps run out if none does.
        with patch.object(runners,"gh",api or Mock(return_value={"id":9})), patch.object(runners,"queued",side_effect=scan), \
             patch.object(runners,"load_images",return_value=(1,{})), patch.object(runners,"refresh_images",return_value=(1,{})), \
             patch.object(runners,"ThreadPoolExecutor",return_value=pool), patch.dict(sys.modules, {"heartbeat":beat}), \
             patch("time.sleep",side_effect=[None]*50):
            with self.assertRaises(KeyboardInterrupt):
                runners.serve(args, None)
        return pool

    def test_a_finished_runner_makes_the_next_scan_read_its_run_again(self):
        job = dict(self.jobs[0], id=81)
        kept = {"total_count":2, "jobs":[job, {"id":82, "name":"Linux (x86_64)", "status":"completed", "labels":["other"]}]}
        other = {"total_count":0, "jobs":[]}
        for outcome in (None, RuntimeError("runner did not receive job 81")):
            future = Mock()
            future.done.return_value = True
            future.result.side_effect = [outcome]
            seen_at_scan, held_at_scan = [], []
            def scan(repo, run, workflow_id, seen):
                seen_at_scan.append(dict(seen))
                held_at_scan.append(runners.serving)
                if len(seen_at_scan) == 3:
                    raise KeyboardInterrupt
                seen.update({"rvisor-modal-11-2": kept, "rvisor-modal-12-1": other})
                return ([(job, "arm64", job["labels"][0])] if len(seen_at_scan) == 1 else []), None
            with self.subTest(outcome=outcome):
                self.serve(scan, future)
                self.assertEqual(seen_at_scan[1], {"rvisor-modal-12-1": other})
                self.assertEqual(held_at_scan, [0, 0, 0])  # counted after the finished runner was reaped

    def test_after_a_restart_running_jobs_are_reattached_before_queued_ones_take_the_slots(self):
        def offer(job_id, status):
            return dict(self.jobs[0], id=job_id, status=status), "arm64", self.jobs[0]["labels"][0]
        scans = []
        def scan(*args):
            scans.append(1)
            if len(scans) == 2:
                raise KeyboardInterrupt
            return [offer(81, "queued"), offer(82, "queued"), offer(83, "in_progress"), offer(84, "in_progress")], None
        future = Mock()
        future.done.return_value = False
        with patch.object(runners, "provision") as provision, patch("builtins.print") as said:
            pool = self.serve(scan, future, heartbeat=Mock())  # with a heartbeat the scan goes on when the slots are full
        self.assertEqual([call.args[4]["id"] for call in pool.submit.call_args_list], [83, 84])
        said.assert_not_called()  # a job that already has its runner did not wait for a slot here
        self.assertIs(pool.submit.call_args.args[0], provision)

    def test_a_coordinator_started_while_github_refuses_calls_waits_and_asks_for_the_workflow_once(self):
        api = Mock(side_effect=[runners.GitHubUnavailable("rate limited for another 900 s"), {"id":9}])
        ids = []
        def scan(repo, run, workflow_id, seen):
            ids.append(workflow_id)
            if len(ids) == 2:
                raise KeyboardInterrupt
            return [], None
        self.serve(scan, api=api)
        self.assertEqual((api.call_count, ids), (2, [9, 9]))

    def test_a_serve_loop_that_no_scan_ends_fails_instead_of_hanging(self):
        def scan(*args):
            return [(dict(self.jobs[0], id=job_id, status="queued"), "arm64", "label") for job_id in (81, 82)], None
        future = Mock()
        future.done.return_value = False
        with self.assertRaises(StopIteration):  # full slots and no heartbeat: the loop sleeps without scanning again
            self.serve(scan, future)

    def test_queued_jobs_are_started_oldest_first(self):
        def offer(job_id, created_at):
            return dict(self.jobs[0], id=job_id, status="queued", created_at=created_at), "arm64", self.jobs[0]["labels"][0]
        scans = []
        def scan(*args):
            scans.append(1)
            if len(scans) == 2:
                raise KeyboardInterrupt
            # GitHub's order: the newest run first.
            return [offer(83, "2026-12-01T14:27:00Z"), offer(82, "2026-12-01T13:54:45Z"), offer(81, "2026-12-01T12:49:39Z")], None
        future = Mock()
        future.done.return_value = False
        pool = self.serve(scan, future, heartbeat=Mock())
        self.assertEqual([call.args[4]["id"] for call in pool.submit.call_args_list], [81, 82])

    def test_a_running_job_is_reattached_before_an_older_queued_one_and_a_job_without_a_time_does_not_stop_the_scan(self):
        def offer(job_id, status, created_at):
            return dict(self.jobs[0], id=job_id, status=status, created_at=created_at), "arm64", self.jobs[0]["labels"][0]
        scans = []
        def scan(*args):
            scans.append(1)
            if len(scans) == 2:
                raise KeyboardInterrupt
            return [offer(83, "queued", "2026-12-01T14:27:00Z"), offer(81, "queued", "2026-12-01T12:49:39Z"),
                    offer(85, "queued", None), offer(84, "in_progress", "2026-12-01T15:00:00Z")], None
        future = Mock()
        future.done.return_value = False
        pool = self.serve(scan, future, heartbeat=Mock())
        self.assertEqual([call.args[4]["id"] for call in pool.submit.call_args_list], [84, 85])

    def started(self, offers, now="2026-12-01T15:00:00Z"):
        scans = []
        def scan(*args):
            scans.append(1)
            if len(scans) == 2:
                raise KeyboardInterrupt
            return [(dict(self.jobs[0], id=job_id, status="queued", created_at=created_at, merge_queue=merge_queue),
                     "arm64", self.jobs[0]["labels"][0]) for job_id, created_at, merge_queue in offers], None
        future = Mock()
        future.done.return_value = False
        with patch("time.time", return_value=runners.calendar.timegm(runners.time.strptime(now, "%Y-%m-%dT%H:%M:%SZ"))), \
             patch("builtins.print") as said:
            pool = self.serve(scan, future, heartbeat=Mock())
        return [call.args[4]["id"] for call in pool.submit.call_args_list], [call.args[0] for call in said.call_args_list]

    def test_merge_queue_entries_are_started_before_older_ordinary_jobs_and_oldest_first_among_themselves(self):
        ids, said = self.started([(81, "2026-12-01T14:40:00Z", False), (82, "2026-12-01T14:55:00Z", True),
                                  (83, "2026-12-01T14:50:00Z", True), (84, "2026-12-01T14:45:00Z", False)])
        self.assertEqual(ids, [83, 82])
        self.assertEqual(said, ["Job 83: merge queue job waited 600 s for a slot", "Job 82: merge queue job waited 300 s for a slot"])

    def test_an_ordinary_job_that_has_waited_thirty_minutes_is_ordered_with_the_merge_queue_entries(self):
        offers = [(81, "2026-12-01T14:30:00Z", False), (82, "2026-12-01T14:55:00Z", True), (83, "2026-12-01T14:50:00Z", True)]
        ids, said = self.started(offers)
        self.assertEqual(ids, [81, 83])
        self.assertEqual(said[0], "Job 81: ordinary job waited 1800 s for a slot")  # ordered with the entries, still ordinary
        self.assertEqual(self.started(offers, now="2026-12-01T14:59:59Z")[0], [83, 82])  # one second short of the limit

    def test_with_no_merge_queue_entry_waiting_ordinary_jobs_take_the_slots_oldest_first(self):
        ids, said = self.started([(82, "2026-12-01T14:55:00Z", False), (81, "2026-12-01T14:50:00Z", False)])
        self.assertEqual(ids, [81, 82])
        self.assertEqual(said[0], "Job 81: ordinary job waited 600 s for a slot")
        ids, said = self.started([(81, "2026-12-01T15:00:02Z", False)])  # GitHub's clock is ahead of this one
        self.assertEqual(said, ["Job 81: ordinary job waited 0 s for a slot"])

    def test_a_job_is_marked_as_a_merge_queue_entry_by_its_run(self):
        self.routes["repos/org/repo/actions/variables/RVISOR_CI_PROVIDER"] = {"value":"modal"}
        def marks():
            with patch.object(runners, "gh", side_effect=lambda path, **kw: self.routes[path]):
                return [j["merge_queue"] for j, _, _ in runners.queued("org/repo", 11, 9)[0]]
        self.assertEqual(marks(), [False])
        self.run["head_branch"] = "devex/trunk-merge/not-an-entry"
        self.assertEqual(marks(), [False])
        self.run["head_branch"] = "trunk-merge/pr-7/0000"
        self.assertEqual(marks(), [False])  # no head repository: not known to be ours
        self.run["head_repository"] = {"full_name": "fork/repo", "owner": {"login": "fork"}}
        self.assertEqual(marks(), [False])
        self.run["head_repository"] = {"full_name": "org/repo", "owner": {"login": "org"}}
        self.assertEqual(marks(), [True])
        self.run.update(event="merge_group", head_branch="gh-readonly-queue/main/pr-7")
        self.assertEqual(marks(), [True])
        self.assertNotIn("merge_queue", self.jobs[0])  # the listing kept between scans is not changed

    def test_no_heartbeat_is_published_while_github_refuses_the_scan(self):
        beats = []
        def scan(*args):
            beats.append(beat.poll_succeeded.call_count)
            if len(beats) == 1:
                raise runners.GitHubUnavailable("rate limited for another 900 s")
            if len(beats) == 3:
                raise KeyboardInterrupt
            return [], None
        beat = Mock()
        self.serve(scan, heartbeat=beat)
        self.assertEqual(beats, [0, 0, 1])

    def test_only_a_listing_with_both_linux_jobs_past_the_gate_is_kept(self):
        def listing(*jobs, total=None):
            return {"total_count": len(jobs) if total is None else total,
                    "jobs": [{"name": name, "status": status, **extra} for name, status, extra in jobs]}
        arm, x86, gate = "Linux (arm64)", "Linux (x86_64)", "coordinator / clock"
        named = {"runner_name": "rvisor-modal-81"}
        self.assertTrue(runners.settled(listing((gate,"completed",{}), (arm,"queued",{}), (x86,"in_progress",named))))
        self.assertTrue(runners.settled(listing((arm,"completed",{}), (x86,"completed",{}))))
        for refused in (listing((gate,"in_progress",named)),
                        listing((arm,"queued",{})),
                        listing((arm,"queued",{}), (x86,"queued",{}), total=3),
                        listing((arm,"queued",{}), (arm,"queued",{}), (x86,"queued",{})),
                        listing((arm,"queued",{}), (x86,"in_progress",{})),
                        listing((arm,"queued",{}), (x86,"in_progress",{"runner_name": None})),
                        *(listing((arm,"queued",{}), (x86,status,{})) for status in ("waiting","pending","requested"))):
            with self.subTest(listing=refused):
                self.assertFalse(runners.settled(refused))

    def test_forged_labels_do_not_opt_in_a_fork(self):
        self.assertEqual(self.select(), [])

    def test_only_the_current_labeled_pr_head_can_start_the_job(self):
        self.pr["labels"] = [{"name": "ci:modal"}]
        self.assertEqual(self.select(), [81])
        self.pr["head"]["sha"] = "different"
        self.assertEqual(self.select(), [])

    def test_ambiguous_matrix_selector_is_refused(self):
        self.pr["labels"] = [{"name": "ci:modal"}]
        self.jobs.append(dict(self.jobs[0], name="different", id=82))
        self.assertEqual(self.select(), [])

    def test_default_provider_allows_normal_prs_but_only_main_pushes(self):
        self.routes["repos/org/repo/actions/variables/RVISOR_CI_PROVIDER"] = {"value": "modal"}
        self.assertEqual(self.select(), [81])
        self.run.update(event="push", head_branch="unrelated")
        self.assertEqual(self.select(), [])
        self.run["head_branch"] = "main"
        self.assertEqual(self.select(), [81])

    def test_restart_picks_up_only_our_in_progress_runner(self):
        self.pr["labels"] = [{"name": "ci:modal"}]
        self.jobs[0].update(status="in_progress", runner_id=22, runner_name="other")
        self.assertEqual(self.select(), [])
        self.jobs[0]["runner_name"] = "rvisor-modal-81"
        self.assertEqual(self.select(), [81])
        sandbox = Mock()
        sandbox.poll.return_value = None
        sandbox.exec.return_value.wait.return_value = 0
        api = Mock(side_effect=[
            {"status": "in_progress", "runner_id": 22}, {"status": "completed"}, None,
        ])
        app = Mock()
        app.name = "test"
        with patch.object(runners, "gh", api), patch.object(runners.modal.Sandbox, "from_name", return_value=sandbox) as lookup, \
             patch.object(runners, "vm") as create, clock():
            runners.provision("org/repo", app, {}, self.jobs[0], "arm64", self.jobs[0]["labels"][0])
        lookup.assert_called_once_with("test", "rvisor-modal-81")
        create.assert_not_called()
        sandbox.exec.assert_called_once_with("touch", "/run/rvisor-ci/assigned", timeout=30)

    def test_a_transient_observation_error_does_not_kill_a_build(self):
        sandbox = Mock()
        sandbox.poll.return_value = None
        sandbox.exec.return_value.wait.return_value = 0
        api = Mock(side_effect=[
            {"runners": []}, {"runner": {"id": 22}, "encoded_jit_config": "one-use"},
            runners.GitHubUnavailable("temporary"), {"status": "in_progress", "runner_id": 22},
            {"status": "completed", "runner_id": 22}, None,
        ])
        with patch.object(runners, "gh", api), patch.object(runners, "vm", return_value=sandbox), clock():
            runners.provision("org/repo", None, {"arm64": "im-abc"}, self.jobs[0], "arm64", self.jobs[0]["labels"][0])
        sandbox.exec.assert_called_once_with("touch", "/run/rvisor-ci/assigned", timeout=30)
        sandbox.terminate.assert_called_once()
        self.assertEqual(api.call_args.args[0], "repos/org/repo/actions/runners/22")

    def test_vm_observation_failure_is_retried(self):
        sandbox = Mock()
        sandbox.poll.side_effect = [modal.exception.ServiceError("unavailable"), None]
        api = Mock(side_effect=[{"runners": []}, {"runner": {"id": 22}, "encoded_jit_config": "once"},
                                {"status": "completed"}, {"busy": False}, None])
        with patch.object(runners, "gh", api), patch.object(runners, "vm", return_value=sandbox), patch("time.sleep"):
            runners.provision("org/repo", None, {"arm64": "im-abc"}, self.jobs[0], "arm64", self.jobs[0]["labels"][0])
        self.assertEqual(sandbox.poll.call_count, 2)
        self.assertEqual(api.call_args.kwargs["method"], "DELETE")

    def lost(self, ended, answer=None, exited=None):
        sandbox = Mock()
        sandbox.poll.return_value = exited
        asked = Mock()
        asked.stdout.read.return_value = "x" * 3000 + " MemAvailable: 12 kB"
        sandbox.exec.side_effect = answer or [asked]
        api = Mock(side_effect=[{"runners": []}, {"runner": {"id": 22}, "encoded_jit_config": "once"},
                                dict(ended, status="completed"), {"busy": False}, None])
        with patch.object(runners, "gh", api), patch.object(runners, "vm", return_value=sandbox), patch("time.sleep"), \
             patch("builtins.print") as said:
            runners.provision("org/repo", None, {"arm64": "im-abc"}, self.jobs[0], "arm64", self.jobs[0]["labels"][0])
        self.assertEqual(sandbox.terminate.call_count, exited is None)
        return sandbox, [call.args[0] for call in said.call_args_list if "lost the runner" in call.args[0]]

    def test_a_job_whose_runner_github_lost_leaves_the_state_of_its_vm_in_the_log(self):
        steps = [{"name": "Checkout", "conclusion": "success"}, {"name": "Tests", "conclusion": None}]
        sandbox, said = self.lost({"conclusion": "failure", "steps": steps})
        self.assertEqual(sandbox.exec.call_args.args[:2], ("sh", "-c"))
        self.assertEqual(sandbox.exec.call_args.kwargs, {"timeout": 20})
        self.assertEqual(len(said), 1)
        self.assertTrue(said[0].startswith("Job 81: GitHub lost the runner; the VM says:\n"))
        self.assertTrue(said[0].endswith(" MemAvailable: 12 kB"))
        self.assertLess(len(said[0]), 2100)  # a VM cannot flood the coordinator's log
        sandbox, said = self.lost({"conclusion": "failure", "steps": steps}, answer=TimeoutError("no reply"))
        self.assertEqual(said, ["Job 81: GitHub lost the runner; the VM says:\nno answer from the VM: no reply"])
        timed_out = Mock()  # the client reports its own timeout as exit status -1 and no output
        timed_out.wait.return_value = -1
        timed_out.stdout.read.return_value = ""
        sandbox, said = self.lost({"conclusion": "failure", "steps": steps}, answer=[timed_out])
        timed_out.wait.assert_called_once()
        self.assertEqual(said, ["Job 81: GitHub lost the runner; the VM says:\nnothing (exit status -1)"])

    def test_a_step_that_carries_no_conclusion_at_all_counts_as_one_without(self):
        sandbox, said = self.lost({"conclusion": "failure", "steps": [{"name": "Checkout", "conclusion": "success"}, {"name": "Tests"}]})
        self.assertEqual(len(said), 1)

    def test_a_vm_that_never_answers_does_not_hold_the_job_s_slot(self):
        stuck = runners.threading.Event()
        steps = [{"name": "Tests", "conclusion": None}]
        with patch.object(runners, "LAST_WORDS_LIMIT", 0.05):
            sandbox, said = self.lost({"conclusion": "failure", "steps": steps}, answer=lambda *args, **kwargs: stuck.wait())
        stuck.set()
        self.assertEqual(said, ["Job 81: GitHub lost the runner; the VM says:\nno answer from the VM in 0.05 s"])

    def test_the_vm_is_asked_by_process_name_only_since_a_command_line_carries_the_registration(self):
        self.assertNotIn("pgrep -f", runners.LAST_WORDS)
        self.assertNotIn("args", runners.LAST_WORDS)
        self.assertNotIn("cmd", runners.LAST_WORDS)

    def test_a_job_that_failed_or_passed_with_its_runner_alive_is_not_asked(self):
        done = [{"name": "Tests", "conclusion": "failure"}, {"name": "Post", "conclusion": "skipped"}]
        for ended in ({"conclusion": "failure", "steps": done}, {"conclusion": "success", "steps": done},
                      {"conclusion": "cancelled", "steps": [{"name": "Tests", "conclusion": None}]}, {"conclusion": "failure"},
                      {"conclusion": "failure", "steps": None}, {"conclusion": "failure", "steps": ["odd"]}, {}):
            with self.subTest(ended=ended):
                sandbox, said = self.lost(ended)
                sandbox.exec.assert_not_called()
                self.assertEqual(said, [])
        lost = {"conclusion": "failure", "steps": [{"name": "Tests", "conclusion": None}]}
        sandbox, said = self.lost(lost, exited=137)  # nothing is left to ask
        sandbox.exec.assert_not_called()
        self.assertEqual(said, [])

    def test_vm_loss_reports_exit_and_leaves_busy_registration_to_github(self):
        sandbox = Mock()
        sandbox.poll.return_value = 137
        api = Mock(side_effect=[{"runners": []}, {"runner": {"id": 22}, "encoded_jit_config": "once"},
                                {"status": "in_progress"}, {"busy": True}])
        with patch.object(runners, "gh", api), patch.object(runners, "vm", return_value=sandbox):
            with self.assertRaisesRegex(RuntimeError, "exited with status 137"):
                runners.provision("org/repo", None, {"arm64": "im-abc"}, self.jobs[0], "arm64", self.jobs[0]["labels"][0])
        sandbox.terminate.assert_not_called()
        self.assertFalse(any(call.kwargs.get("method") == "DELETE" for call in api.call_args_list))

    def test_memory_fork_receives_its_own_registration_after_restoring(self):
        sb = Mock()
        sb.poll.return_value = None
        handoff = Mock()
        handoff.wait.return_value = 0
        release = Mock()
        release.wait.return_value = 0
        sb.exec.side_effect = [handoff, release]
        api = Mock(side_effect=[{"runners": []}, {"runner": {"id": 22}, "encoded_jit_config": "one-use"},
                                {"status": "in_progress", "runner_id": 22}, {"status": "completed"}, None])
        template = {"arm64": {"filesystem": "im-example", "memory": "sn-example"}}
        with patch.object(runners, "gh", api), patch.object(runners, "vm") as create, clock(), \
             patch.object(runners.modal.Sandbox, "_experimental_from_snapshot", return_value=sb) as restore:
            runners.provision("org/repo", None, template, self.jobs[0], "arm64", self.jobs[0]["labels"][0], True)
        create.assert_not_called()
        self.assertEqual(restore.call_args.kwargs["name"], "rvisor-modal-81")
        handoff.stdin.write.assert_called_once_with("one-use\n")
        sb.stdin.write.assert_not_called()
        self.assertEqual(sb.exec.call_args.args, ("touch", "/run/rvisor-ci/assigned"))

    def test_expired_memory_uses_the_paired_filesystem_and_a_fresh_jit(self):
        sb = Mock()
        sb.poll.return_value = None
        api = Mock(side_effect=[{"runners": []}, {"runner": {"id": 22}, "encoded_jit_config": "one-use"},
                                {"status": "completed"}, None])
        template = {"arm64": {"filesystem": "im-example", "memory": "sn-expired"}}
        with patch.object(runners, "gh", api), patch.object(runners, "vm", return_value=sb) as create, \
             patch.object(runners.modal.Image, "from_id") as image, \
             patch.object(runners.modal.Sandbox, "_experimental_from_snapshot", side_effect=modal.exception.NotFoundError()):
            runners.provision("org/repo", None, template, self.jobs[0], "arm64", self.jobs[0]["labels"][0], True)
        image.assert_called_once_with("im-example")
        self.assertEqual(create.call_args.kwargs["name"], "rvisor-modal-81")
        sb.stdin.write.assert_called_once_with("one-use\n")

    def test_unexpected_job_assignment_cannot_release_the_vm(self):
        sandbox = Mock()
        sandbox.poll.return_value = None
        api = Mock(side_effect=[
            {"runners": []}, {"runner": {"id": 22}, "encoded_jit_config": "one-use"},
            {"status": "in_progress", "runner_id": 23}, None,
        ])
        with patch.object(runners, "gh", api), patch.object(runners, "vm", return_value=sandbox), \
             patch("time.monotonic", side_effect=[0, 0, 151]):
            with self.assertRaisesRegex(RuntimeError, "did not receive"):
                runners.provision("org/repo", None, {"arm64": "im-abc"}, self.jobs[0], "arm64", self.jobs[0]["labels"][0])
        sandbox.exec.assert_not_called()
        sandbox.terminate.assert_called_once()
