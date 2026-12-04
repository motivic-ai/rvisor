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
        self.assertEqual(ci_plan.plan(["docs/swaths/devex.md", "crates/rvisor/AGENTS.md", "LICENSE"]), (False, "none", "", False, False, False, False, False))
        self.assertEqual(ci_plan.plan([]), (False, "none", "", False, False, False, False, False))

    def test_root_and_workflow_files_select_everything(self):
        self.assertEqual(ci_plan.ALL, (True, "--workspace", "", True, True, True, True, True))
        for f in ("Cargo.lock", ".github/workflows/ci.yml", "crates/xtask/src/main.rs", "no/such/place.rs"):
            self.assertEqual(ci_plan.plan([f]), ci_plan.ALL, f)

    def test_crate_selects_itself_and_its_users(self):
        check, tests, test_filter, _, _, _, _, _ = ci_plan.plan(["crates/rvisor-guest/src/lib.rs"])
        self.assertTrue(check)
        self.assertEqual(tests, "--workspace")
        parts = test_filter.split(" | ")
        self.assertEqual(parts, sorted(parts))
        self.assertIn("package(rvisor-guest)", parts)
        self.assertIn("package(rvisor-warden)", parts)
        self.assertTrue(all(p.startswith("package(") and p.endswith(")") for p in parts))

    def test_python_alone_runs_the_stack_steps_and_the_checks(self):
        self.assertEqual(ci_plan.plan(["python/src/rvisor/__init__.py"]), (True, "none", "", True, False, False, False, False))
        self.assertEqual(ci_plan.plan(["e2e/run_e2e.py"]), (True, "none", "", True, False, False, False, False))

    def test_ci_workflow_avoids_per_crate_cargo_test_p_rebuilds(self):
        workflows = os.path.join(ROOT, ".github", "workflows")
        path = os.path.join(workflows, "ci.yml")
        if not os.path.exists(path):
            path = os.path.join(workflows, "ci.yml.old")
        with open(path, encoding="utf-8") as f:
            workflow = f.read()
        self.assertNotIn("cargo test -p", workflow)

    def test_dashboard_and_examples_do_not_trigger_all(self):
        for path in ("dashboard/src/App.tsx", "dashboard/dev_server.py", "examples/chat/app.py"):
            with self.subTest(path=path):
                self.assertEqual(ci_plan.plan([path]), (True, "none", "", False, False, False, False, False))

    def test_new_runs_edges_select_consumers(self):
        edges = (
            ("crates/rvisor-guest/src/lib.rs", "package(rvisor-vivid)"),
            ("crates/rvisor-warden/src/main.rs", "package(rvisor-guest)"),
            ("crates/rvisor-warden/src/main.rs", "package(rvisor-bench)"),
            ("crates/rvisor-infra-api/src/lib.rs", "package(rvisor-bench)"),
            ("crates/rvisor-warden-gpuio/src/lib.rs", "package(rvisor-warden-gpu)"),
            ("crates/rvisor-infra-log/src/lib.rs", "package(rvisor-infra-autoscaler)"),
            ("crates/rvisor-infra-log/src/lib.rs", "package(rvisor-infra-edge)"),
            ("crates/rvisor-infra-log/src/lib.rs", "package(rvisor-infra-registry)"),
            ("crates/rvisor-infra-log/src/lib.rs", "package(rvisor-infra-volume)"),
            ("crates/rvisor-worker-pager/src/lib.rs", "package(rvisor-infra-volume)"),
            ("crates/rvisor-worker-switch/src/lib.rs", "package(rvisor-infra-edge)"),
            ("crates/rvisor-image/src/lib.rs", "package(rvisor-infra-registry)"),
        )
        for path, expected in edges:
            with self.subTest(path=path, expected=expected):
                _, _, test_filter, *_ = ci_plan.plan([path])
                self.assertIn(expected, test_filter.split(" | "))

    def test_gpu_crates_and_e2e_select_gpu_step(self):
        for path in ("crates/rvisor-warden-gpu/src/lib.rs", "crates/rvisor-warden-gpuio/src/lib.rs"):
            check, tests, test_filter, _stack, _warden, gpu, _vivid, _ = ci_plan.plan([path])
            self.assertTrue(check, path)
            self.assertEqual(tests, "--workspace", path)
            self.assertTrue(gpu, path)
            self.assertIn("package(rvisor-bench)", test_filter, path)

        self.assertEqual(ci_plan.plan(["e2e/run_gpu_e2e.py"]), (True, "none", "", False, False, True, False, False))
        self.assertEqual(ci_plan.plan(["e2e/test_gpu_e2e.py"]), (True, "none", "", False, False, True, False, False))
        self.assertEqual(ci_plan.plan(["e2e/gpu/cases.py"]), (True, "none", "", False, False, True, False, False))

        _, _, _, _, _, edge_gpu, _, _ = ci_plan.plan(["crates/rvisor-infra-edge/src/lib.rs"])
        self.assertFalse(edge_gpu)

    def test_vivid_crates_select_vivid_step(self):
        for path in (
            "crates/rvisor-vivid/src/lib.rs",
            "crates/rvisor-kernel-platform/src/lib.rs",
            "crates/rvisor-guest/src/bin/rvisor-vivid-agent.rs",
            "crates/rvisor-protocol/src/lib.rs",
        ):
            check, tests, test_filter, _stack, _warden, _gpu, vivid, _ = ci_plan.plan([path])
            self.assertTrue(check, path)
            self.assertEqual(tests, "--workspace", path)
            self.assertTrue(vivid, path)
            self.assertIn("package(rvisor-vivid)", test_filter, path)

        _, _, _, _, _, _, newc_vivid, _ = ci_plan.plan(["crates/xtask/src/newc.rs"])
        self.assertTrue(newc_vivid)

        _, _, _, _, _, _, lease_vivid, _ = ci_plan.plan(["crates/rvisor-lease/src/lib.rs"])
        self.assertFalse(lease_vivid)

        _, _, _, _, _, _, md_vivid, _ = ci_plan.plan(["README.md"])
        self.assertFalse(md_vivid)

    def test_edge_step_selection(self):
        for path, expected in (
            ("crates/rvisor-infra-edge/src/lib.rs", True),
            ("crates/rvisor-worker-switch/src/lib.rs", True),
            ("crates/rvisor-sdk/src/lib.rs", False),
            ("README.md", False),
        ):
            with self.subTest(path=path):
                *_, edge = ci_plan.plan([path])
                self.assertEqual(edge, expected)

    def test_an_edge_change_runs_the_cli_tests_that_start_the_edge(self):
        _, _, test_filter, stack, *_ = ci_plan.plan(["crates/rvisor-infra-edge/src/lib.rs"])
        self.assertIn("package(rvisor)", test_filter.split(" | "))
        self.assertTrue(stack)

    def test_mixed_docs_and_code_is_the_code(self):
        self.assertEqual(ci_plan.plan(["docs/x.md", "crates/rvisor-guest/src/lib.rs"]), ci_plan.plan(["crates/rvisor-guest/src/lib.rs"]))

    def test_main_all_emits_eight_output_lines(self):
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            ci_plan.main(["--all"])
        self.assertEqual(out.getvalue(), "check=true\ntests=--workspace\ntest_filter=\nstack=true\nwarden=true\ngpu=true\nvivid=true\nedge=true\n")

    def test_main_files_emits_test_filter_for_partial_crate_diff(self):
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            ci_plan.main(["--files", "crates/rvisor-guest/src/lib.rs"])
        lines = dict(line.split("=", 1) for line in out.getvalue().splitlines())
        self.assertEqual(list(lines.keys()), ["check", "tests", "test_filter", "stack", "warden", "gpu", "vivid", "edge"])
        self.assertEqual(lines["check"], "true")
        self.assertEqual(lines["tests"], "--workspace")
        self.assertIn("package(rvisor-guest)", lines["test_filter"])
        self.assertIn("package(rvisor-warden)", lines["test_filter"])


class Event(unittest.TestCase):
    def test_pull_request_compares_its_merge_commit_with_its_base(self):
        self.assertEqual(ci_plan.revs("pull_request", {}), ("HEAD^1", "HEAD"))

    def test_merge_group_compares_main_with_the_entry_head(self):
        payload = {"merge_group": {"base_sha": "b" * 40, "head_sha": "h" * 40, "base_ref": "refs/heads/main"}}
        self.assertEqual(ci_plan.revs("merge_group", payload), ("refs/heads/main", "h" * 40))

    def test_trunk_merge_push_compares_main_with_after(self):
        payload = {"ref": "refs/heads/trunk-merge/pr-42", "after": "a" * 40}
        self.assertEqual(ci_plan.revs("push", payload), ("refs/heads/main", "a" * 40))

    def test_push_and_anything_else_run_everything(self):
        self.assertIsNone(ci_plan.revs("push", {}))
        self.assertIsNone(ci_plan.revs("push", {"ref": "refs/heads/main", "after": "a" * 40}))
        self.assertIsNone(ci_plan.revs("workflow_dispatch", {}))


class Queue(unittest.TestCase):
    """Queue entries on top of main, the first batching two pull requests, checked out shallow as CI does."""

    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        env = mock.patch.dict(os.environ, GIT_ENV)
        env.start()
        self.addCleanup(env.stop)
        self.origin = os.path.join(tmp.name, "origin")
        os.mkdir(self.origin)
        git(self.origin, "init", "-q", "-b", "main")
        git(self.origin, "config", "uploadpack.allowAnySHA1InWant", "true")
        commit(self.origin, "README.md")
        self.main = commit(self.origin, "crates/old/src/lib.rs")
        git(self.origin, "checkout", "-q", "-b", "gh-readonly-queue/main/pr-2")
        self.first = commit(self.origin, "python/first.py")
        self.head = commit(self.origin, "docs/é.md")
        git(self.origin, "checkout", "-q", "-b", "gh-readonly-queue/main/pr-3", self.main)
        self.docs = commit(self.origin, "docs/only.md")
        self.work = os.path.join(tmp.name, "work")
        git(tmp.name, "clone", "-q", "--depth=1", "--branch", "gh-readonly-queue/main/pr-2", "file://" + self.origin, self.work)
        cwd = os.getcwd()
        os.chdir(self.work)
        self.addCleanup(os.chdir, cwd)

    def entry(self, base_sha, head_sha):
        return ci_plan.revs("merge_group", {"merge_group": {"base_sha": base_sha, "base_ref": "refs/heads/main", "head_sha": head_sha}})

    def test_the_diff_is_everything_the_entry_adds_to_main_whatever_base_sha_is(self):
        for base_sha in (self.main, self.first):
            self.assertEqual(sorted(ci_plan.changed(*self.entry(base_sha, self.head))), ["docs/é.md", "python/first.py"])

    def test_the_diff_starts_at_the_current_tip_of_main(self):
        git(self.origin, "update-ref", "refs/heads/main", self.first)
        self.assertEqual(ci_plan.changed(*self.entry(self.main, self.head)), ["docs/é.md"])

    def test_a_full_clone_stays_full(self):
        full = os.path.join(self.work, "..", "full")
        git(self.work, "clone", "-q", "--no-local", "file://" + self.origin, full)
        os.chdir(full)
        ci_plan.changed(*self.entry(self.main, self.docs))
        self.assertEqual(git(full, "rev-parse", "--is-shallow-repository"), "false")

    def test_docs_only_entry_concludes_without_the_toolchain_steps(self):
        event = os.path.join(self.work, "..", "event.json")
        with open(event, "w") as f:
            json.dump({"merge_group": {"base_sha": self.main, "base_ref": "refs/heads/main", "head_sha": self.docs}}, f)
        out = io.StringIO()
        with mock.patch.dict(os.environ, {"GITHUB_EVENT_NAME": "merge_group", "GITHUB_EVENT_PATH": event}), contextlib.redirect_stdout(out):
            ci_plan.main(["--event"])
        self.assertEqual(out.getvalue(), "check=false\ntests=none\ntest_filter=\nstack=false\nwarden=false\ngpu=false\nvivid=false\nedge=false\n")


if __name__ == "__main__":
    unittest.main()
