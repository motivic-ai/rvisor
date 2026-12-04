import hashlib
import importlib.util
import io
import re
import subprocess
import sys
from pathlib import Path
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import Mock, patch

modal_dir = Path(__file__).parents[1] / 'modal'
_active_workflow = modal_dir.parent / 'workflows/ci.yml'
workflow = _active_workflow if _active_workflow.exists() else modal_dir.parent / 'workflows/ci.yml.old'
spec = importlib.util.spec_from_file_location('live_shards', modal_dir / 'live_shards.py')
live = importlib.util.module_from_spec(spec)
spec.loader.exec_module(live)
HEAD, MERGE = "1" * 40, "2" * 40
REPO = "owner/project"


class LiveShards(unittest.TestCase):
    def setUp(self):
        self.run = dict(event="pull_request", head_branch="topic", head_sha=HEAD, pull_requests=[{"number": 27}])
        self.pr = {"state":"open", "head":{"sha":HEAD}, "base":{"repo":{"full_name":REPO}}, "merge_commit_sha":MERGE}
        self.ref = {"ref":"refs/pull/27/merge", "object":{"type":"commit", "sha":MERGE}}

    def test_public_merge_ref_is_required_and_is_not_the_pr_head(self):
        api = Mock(side_effect=[self.pr, self.ref])
        self.assertEqual(live.revision(REPO, self.run, api), MERGE)
        self.assertEqual(api.call_args.args, ("repos/owner/project/git/ref/pull/27/merge",))
        for ref in (None, {**self.ref, "ref":"refs/heads/topic"},
                    {**self.ref, "object":{"type":"commit", "sha":HEAD}}):
            self.assertIsNone(live.revision(REPO, self.run, Mock(side_effect=[self.pr, ref])))
        self.pr["head"]["sha"] = "3"*40
        self.assertIsNone(live.revision(REPO, self.run, Mock(return_value=self.pr)))

    def test_dispatch_and_merge_queue_use_only_immutable_event_head(self):
        no_calls = Mock(side_effect=AssertionError)
        for event in ("workflow_dispatch","merge_group"):
            self.assertEqual(live.revision(REPO, {**self.run, "event":event}, no_calls), HEAD)
        for field in ({"event":"push"}, {"event":"workflow_dispatch","head_branch":"main"},
                      {"event":"workflow_dispatch","head_sha":"some-ref"}, {"pull_requests":[{"number":"27/x"}]}):
            self.assertIsNone(live.revision(REPO, {**self.run,**field}, no_calls))
        self.assertIsNone(live.revision("../other/path", self.run, no_calls))

    def test_workflow_changes_and_stale_trusted_digest_fall_back(self):
        checked = workflow.read_bytes()
        self.assertEqual(hashlib.sha256(checked).hexdigest(), live.WORKFLOW_SHA256)
        job = {"run_id":11}
        for raw, result in ((checked,(MERGE,checked)), (checked+b"\n",None)):
            with patch.object(live, "urlopen", return_value=io.BytesIO(raw)) as get:
                self.assertEqual(live.offer(REPO, job, Mock(side_effect=[self.run,self.pr,self.ref])), result)
                self.assertIn(MERGE, get.call_args.args[0])
        with patch.object(live,"WORKFLOW_SHA256","0"*64), patch.object(live,"urlopen") as get:
            self.assertIsNone(live.offer(REPO, job, Mock(side_effect=[self.run,self.pr,self.ref])))
            get.assert_not_called()

    def test_claim_is_idempotent_and_cannot_override_a_native_withdrawal(self):
        with TemporaryDirectory() as tmp:
            root=Path(tmp)
            (root/"gate").mkdir()
            request=root/"request"
            sb=Mock()
            def shell(*argv):
                args=[a.replace('/tmp/rvisor-ci-request-shards',str(request)) for a in argv]
                code=subprocess.run(args,capture_output=True).returncode
                return Mock(wait=Mock(return_value=code))
            sb.exec.side_effect=shell
            with patch.object(live,"STATE",str(root)):
                self.assertFalse(live.claim(sb))
                request.touch()
                self.assertTrue(live.claim(sb))
                self.assertTrue(live.claim(sb))
                owner=root/"gate/owner"
                self.assertEqual(owner.readlink(),Path("restored"))
                (root/"result").write_text("passed\n")
                self.assertFalse(live.claim(sb))
                (root/"result").unlink()
                owner.unlink()
                owner.symlink_to("native")
                self.assertFalse(live.claim(sb))

    def test_an_offer_to_a_held_worker_is_dropped_once_the_worker_is_released(self):
        with TemporaryDirectory() as tmp:
            root, sb, limits = Path(tmp), Mock(), []
            def shell(*argv, timeout=None):
                limits.append(timeout)
                args = [a.replace('/run/rvisor-ci/assigned', str(root/"assigned")) for a in argv]
                return Mock(wait=Mock(return_value=subprocess.run(args, capture_output=True).returncode))
            sb.exec.side_effect = shell
            offer = root/"shards/offer"
            with patch.object(live, "STATE", str(root/"shards")):
                self.assertTrue(live.publish_offer(sb, HEAD, True))
                self.assertEqual(offer.read_text(), HEAD + "\n")
                offer.unlink()
                (root/"assigned").touch()
                self.assertFalse(live.publish_offer(sb, HEAD, True))
                self.assertFalse(offer.exists())
                self.assertTrue(live.publish_offer(sb, HEAD))  # a reattached job was released before the restart
                self.assertTrue(offer.exists())
            self.assertEqual(limits, [30, 30, 30])

    def test_coordinator_result_is_data_and_an_expired_seed_requests_native_execution(self):
        hostile_output = '$(touch /tmp/example)\n::error::marker'
        sb, send = Mock(), Mock()
        sb.exec.return_value.wait.return_value = 0
        live.deliver(sb,"native",hostile_output,send)
        self.assertNotIn(hostile_output,str(sb.exec.call_args))
        self.assertEqual(send.call_args.args[1], "native\n"+hostile_output+"\n")

    def test_native_fallback_and_shard_completion_have_separate_workflow_paths(self):
        s = workflow.read_text()
        step = s.split("      - name: Run full workspace",1)[1].split("      - name:",1)[0]
        for predicate in ("inputs.main_steps != true","github.ref != 'refs/heads/main'","test_filter == ''",
                          "tests == '--workspace'","stack == 'true'","warden == 'true'","gpu == 'true'"):
            self.assertIn(predicate,step)
        script = step.split("        run: |\n",1)[1]
        script='\n'.join(line[10:] for line in script.splitlines())
        with TemporaryDirectory() as tmp:
            root=Path(tmp);state=root/'state';state.mkdir()
            script=script.replace("/run/rvisor-ci/shards",str(state)).replace("/tmp/rvisor-ci-",tmp+"/")
            for result, match, expected_status, expected_output in (
                ('passed',True,0,'covered=true'), ('failed',True,1,''), ('native',True,0,''), ('passed',False,0,'')):
                (state/'offer').write_text(HEAD if match else MERGE)
                (state/'result').write_text(result+'\n##[error]legacy command\n::error::new command')
                out=root/'actions-output';out.write_text('')
                # Supply a fixed checkout result so this unit test needs no real GitHub repo.
                cmd=script.replace('$(git rev-parse HEAD)',HEAD).replace('/proc/sys/kernel/random/uuid','/dev/stdin')
                done=subprocess.run(['bash','-c',cmd],env={'GITHUB_SHA':HEAD,'GITHUB_OUTPUT':str(out)},capture_output=True,input=b'27ba68be-31bc-4ffc-b779-5e4f5e3177a1\n')
                if match:
                    log=done.stdout.decode()
                    guard=re.search(r'::stop-commands::([0-9a-f-]+)\n',log)[1]
                    disabled=log.split(f'::stop-commands::{guard}\n',1)[1].split(f'\n::{guard}::\n',1)
                    self.assertEqual(len(disabled),2)
                    self.assertIn('##[error]legacy command\n::error::new command',disabled[0])
                self.assertEqual(done.returncode,expected_status)
                self.assertEqual(out.read_text().strip(),expected_output)
        vivid = "matrix.arch == 'x86_64' && steps.plan.outputs.vivid != 'false'"
        native_steps = {
            "Restore the Vivid guest fixture cache",
            "Build the x86_64 Vivid guest fixture",
            "Vivid tests that boot Linux must have booted it, not skipped",
        }
        steps = s[s.index("      - name: Configure low-memory"):].split("      - name: ")[1:]
        conditions = {step.splitlines()[0]: next(line.strip() for line in step.splitlines()
                      if line.startswith("        if:")) for step in steps}
        for name in native_steps:
            self.assertEqual(conditions[name], "if: " + vivid)
        edge = "steps.plan.outputs.edge == 'true'"
        edge_step = "Require both edge network-namespace tests to run"
        self.assertEqual(conditions[edge_step], "if: " + edge)
        self.assertIn('          RVISOR_REQUIRE_EDGE_NETNS: "1"\n', next(x for x in steps if x.startswith(edge_step)))
        native_steps.add(edge_step)
        for name in ("Install cargo-nextest", "Configure low-memory host linker (ld.lld)"):
            self.assertIn(" || (" + vivid + ")", conditions[name])
            self.assertIn(" || " + edge, conditions[name])
        el2 = "arm64 KVM and Vivid tests in an emulated-EL2 guest"
        self.assertEqual(conditions[el2], "if: " + vivid.replace(" && ", " && github.ref != 'refs/heads/main' && "))
        native_steps.add(el2)
        for name, pred in conditions.items():
            if name not in native_steps:
                self.assertTrue("inputs.main_steps" in pred or "steps.shards.outputs.covered != 'true'" in pred, pred)

    def test_measured_guests_only_receive_local_workflow_and_public_revision(self):
        bench=Mock()
        bench.trial.return_value={"tests":2}
        template={"x86_64":{"filesystem":"im-validated"}}
        owned=object()
        with patch.dict(sys.modules,{"shard_bench":bench}):
            summary=live.execute(REPO,None,template,"x86_64",MERGE,b"reviewed workflow",owned)
        bench.prepare.assert_called_once_with(None,template,MERGE,"x86_64",workflow=b"reviewed workflow",repo=REPO,owned=owned)
        bench.trial.assert_called_once_with(None,"x86_64",bench.prepare.return_value,8,split_worker=True,
                                            workflow=b"reviewed workflow",owned=owned)
        self.assertIn(MERGE,summary)


if __name__ == "__main__":
    unittest.main()
