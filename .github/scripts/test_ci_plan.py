import contextlib
import importlib.util
import io
import json
import os
import subprocess
import tempfile
import unittest
from unittest import mock

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(os.path.dirname(HERE))
spec = importlib.util.spec_from_file_location("ci_plan", os.path.join(HERE, "ci-plan.py"))
ci_plan = importlib.util.module_from_spec(spec)
spec.loader.exec_module(ci_plan)

GIT_ENV = {"GIT_CONFIG_GLOBAL": os.devnull, "GIT_CONFIG_NOSYSTEM": "1", "GIT_AUTHOR_NAME": "t", "GIT_AUTHOR_EMAIL": "t@t", "GIT_COMMITTER_NAME": "t", "GIT_COMMITTER_EMAIL": "t@t"}


def git(cwd, *args):
    return subprocess.check_output(["git", *args], cwd=cwd, text=True, stderr=subprocess.DEVNULL).strip()


def commit(repo, path):
    os.makedirs(os.path.dirname(os.path.join(repo, path)) or repo, exist_ok=True)
    with open(os.path.join(repo, path), "w") as f:
        f.write(path)
    git(repo, "add", path)
    git(repo, "commit", "-q", "-m", path)
    return git(repo, "rev-parse", "HEAD")


class Plan(unittest.TestCase):
    def setUp(self):
        cwd = os.getcwd()
        os.chdir(ROOT)
        self.addCleanup(os.chdir, cwd)

    def test_docs_only_selects_nothing(self):
        self.assertEqual(ci_plan.plan(["docs/swaths/devex.md", "crates/rvisor/AGENTS.md", "LICENSE"]), (False, "none", False, False))
        self.assertEqual(ci_plan.plan([]), (False, "none", False, False))

    def test_root_and_workflow_files_select_everything(self):
        for f in ("Cargo.lock", ".github/workflows/ci.yml", "crates/xtask/src/main.rs", "no/such/place.rs"):
            self.assertEqual(ci_plan.plan([f]), ci_plan.ALL, f)

    def test_crate_selects_itself_and_its_users(self):
        check, tests, _, _ = ci_plan.plan(["crates/rvisor-guest/src/lib.rs"])
        self.assertTrue(check)
        self.assertIn("-p rvisor-guest", tests)

    def test_python_alone_runs_the_stack_steps_and_the_checks(self):
        self.assertEqual(ci_plan.plan(["python/src/rvisor/__init__.py"]), (True, "none", True, False))

    def test_mixed_docs_and_code_is_the_code(self):
        self.assertEqual(ci_plan.plan(["docs/x.md", "crates/rvisor-guest/src/lib.rs"]), ci_plan.plan(["crates/rvisor-guest/src/lib.rs"]))


class Event(unittest.TestCase):
    def test_pull_request_compares_its_merge_commit_with_its_base(self):
        self.assertEqual(ci_plan.revs("pull_request", {}), ("HEAD^1", "HEAD"))

    def test_merge_group_compares_the_queue_base_with_the_entry_head(self):
        payload = {"merge_group": {"base_sha": "b" * 40, "head_sha": "h" * 40, "base_ref": "refs/heads/main"}}
        self.assertEqual(ci_plan.revs("merge_group", payload), ("b" * 40, "h" * 40))

    def test_push_and_anything_else_run_everything(self):
        self.assertIsNone(ci_plan.revs("push", {}))
        self.assertIsNone(ci_plan.revs("workflow_dispatch", {}))


class Queue(unittest.TestCase):
    """A queue entry batching two pull requests, checked out shallow as CI does."""

    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        env = mock.patch.dict(os.environ, GIT_ENV)
        env.start()
        self.addCleanup(env.stop)
        origin = os.path.join(tmp.name, "origin")
        os.mkdir(origin)
        git(origin, "init", "-q", "-b", "main")
        git(origin, "config", "uploadpack.allowAnySHA1InWant", "true")
        commit(origin, "README.md")
        self.base = commit(origin, "crates/old/src/lib.rs")
        self.first = commit(origin, "python/first.py")
        self.head = commit(origin, "docs/second.md")
        self.work = os.path.join(tmp.name, "work")
        git(tmp.name, "clone", "-q", "--depth=1", "file://" + origin, self.work)
        cwd = os.getcwd()
        os.chdir(self.work)
        self.addCleanup(os.chdir, cwd)

    def test_base_is_fetched_and_the_diff_covers_every_batched_pull_request(self):
        self.assertNotEqual(subprocess.run(["git", "cat-file", "-e", self.base + "^{commit}"], stderr=subprocess.DEVNULL).returncode, 0)
        self.assertEqual(sorted(ci_plan.changed(self.base, self.head)), ["docs/second.md", "python/first.py"])

    def test_docs_only_entry_concludes_without_the_toolchain_steps(self):
        event = os.path.join(self.work, "..", "event.json")
        with open(event, "w") as f:
            json.dump({"merge_group": {"base_sha": self.first, "head_sha": self.head}}, f)
        out = io.StringIO()
        with mock.patch.dict(os.environ, {"GITHUB_EVENT_NAME": "merge_group", "GITHUB_EVENT_PATH": event}), contextlib.redirect_stdout(out):
            ci_plan.main(["--event"])
        self.assertEqual(out.getvalue(), "check=false\ntests=none\nstack=false\nwarden=false\n")


if __name__ == "__main__":
    unittest.main()
