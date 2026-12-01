import importlib.util
import os
import tempfile
from pathlib import Path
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
             patch.object(runners,"vm",return_value=sb), patch.object(runners.modal.Image,"from_id"), patch("time.sleep"):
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
             patch("time.sleep"):
            runners.provision("org/repo", Mock(), {"arm64":{"filesystem":"im-fs"}}, job, "arm64",
                              job["labels"][0], shards=True)
        self.assertEqual(live.deliver.call_count,2)
        self.assertEqual(live.deliver.call_args.args[1],"native")
        live.offer.assert_not_called()
        live.execute.assert_not_called()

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
             patch.object(runners, "vm") as create, patch("time.sleep"):
            runners.provision("org/repo", app, {}, self.jobs[0], "arm64", self.jobs[0]["labels"][0])
        lookup.assert_called_once_with("test", "rvisor-modal-81")
        create.assert_not_called()
        sandbox.exec.assert_called_once_with("touch", "/run/rvisor-ci/assigned")

    def test_a_transient_observation_error_does_not_kill_a_build(self):
        sandbox = Mock()
        sandbox.poll.return_value = None
        sandbox.exec.return_value.wait.return_value = 0
        api = Mock(side_effect=[
            {"runners": []}, {"runner": {"id": 22}, "encoded_jit_config": "one-use"},
            runners.GitHubUnavailable("temporary"), {"status": "in_progress", "runner_id": 22},
            {"status": "completed", "runner_id": 22}, None,
        ])
        with patch.object(runners, "gh", api), patch.object(runners, "vm", return_value=sandbox), patch("time.sleep"):
            runners.provision("org/repo", None, {"arm64": "im-abc"}, self.jobs[0], "arm64", self.jobs[0]["labels"][0])
        sandbox.exec.assert_called_once_with("touch", "/run/rvisor-ci/assigned")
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
        with patch.object(runners, "gh", api), patch.object(runners, "vm") as create, patch("time.sleep"), \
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
             patch("time.monotonic", side_effect=[0, 151]):
            with self.assertRaisesRegex(RuntimeError, "did not receive"):
                runners.provision("org/repo", None, {"arm64": "im-abc"}, self.jobs[0], "arm64", self.jobs[0]["labels"][0])
        sandbox.exec.assert_not_called()
        sandbox.terminate.assert_called_once()
