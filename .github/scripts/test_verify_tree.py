import subprocess
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).with_name("verify-tree.sh")
WORKFLOW = Path(__file__).parents[1] / "workflows" / "ci.yml"


class VerifyTree(unittest.TestCase):
    def run_in(self, repo):
        return subprocess.run(["bash", str(SCRIPT)], cwd=repo, capture_output=True, text=True)

    def test_a_file_of_zeros_of_the_same_length_fails_by_name(self):
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp)
            git = ["git", "-c", "user.name=t", "-c", "user.email=t@example.invalid"]
            subprocess.run(["git", "init", "-q"], cwd=repo, check=True)
            (repo / "dir").mkdir()
            (repo / "dir" / "kept.rs").write_text("fn kept() {}\n")
            (repo / "dir" / "torn file.rs").write_text("fn torn() {}\n")
            subprocess.run(git + ["add", "."], cwd=repo, check=True)
            subprocess.run(git + ["commit", "-q", "-m", "seed"], cwd=repo, check=True)

            clean = self.run_in(repo)
            self.assertEqual(clean.returncode, 0, clean.stdout + clean.stderr)
            self.assertIn("0 of 2 tracked files differ from the index\n", clean.stdout)

            torn = repo / "dir" / "torn file.rs"
            torn.write_bytes(bytes(torn.stat().st_size))
            failed = self.run_in(repo)
            self.assertEqual(failed.returncode, 1, failed.stdout + failed.stderr)
            self.assertIn("1 of 2 tracked files differ from the index\n", failed.stdout)
            self.assertIn("DIFFER dir/torn file.rs: index 13 bytes,", failed.stdout)
            self.assertIn(" 0 of them not NUL\n", failed.stdout)
            self.assertNotIn("kept.rs", failed.stdout)

            torn.unlink()
            missing = self.run_in(repo)
            self.assertEqual(missing.returncode, 1, missing.stdout + missing.stderr)

    def test_the_workflow_checks_before_the_tests_and_after_a_failure(self):
        steps = WORKFLOW.read_text().split("      - name: ")[1:]
        names = [step.splitlines()[0] for step in steps]
        check = names.index("Tracked files still match the index")
        self.assertEqual(names[check + 1], "Run default workspace tests (main stays green)")
        self.assertIn("run: bash .github/scripts/verify-tree.sh\n", steps[check])
        self.assertEqual(names[-1], "After a failure, tracked files against the index from memory and from the disk")
        self.assertIn("        if: failure() && ", steps[-1])
        self.assertIn("verify-tree.sh --drop\n", steps[-1])


if __name__ == "__main__":
    unittest.main()
