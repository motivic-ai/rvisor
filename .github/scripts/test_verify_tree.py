import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).with_name("verify-tree.py")
WORKFLOW = Path(__file__).parents[1] / "workflows" / "ci.yml"
GIT = ["git", "-c", "user.name=t", "-c", "user.email=t@example.invalid"]
BLOB = "[0-9a-f]{40}"


class VerifyTree(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.repo = Path(tmp.name) / "repo"
        self.repo.mkdir()
        subprocess.run(["git", "init", "-q"], cwd=self.repo, check=True)

    def commit(self, files):
        for name, text in files.items():
            (self.repo / name).parent.mkdir(exist_ok=True)
            (self.repo / name).write_text(text)
        subprocess.run(GIT + ["add", "."], cwd=self.repo, check=True)
        subprocess.run(GIT + ["commit", "-q", "-m", "seed"], cwd=self.repo, check=True)

    def verify(self, *args, cwd=None, drop=None):
        env = dict(os.environ, **({"VERIFY_TREE_DROP": drop} if drop is not None else {}))
        return subprocess.run(
            [sys.executable, "-B", str(SCRIPT), *args], cwd=cwd or self.repo, env=env, capture_output=True, text=True
        )

    def test_a_file_of_zeros_of_the_same_length_fails_by_name(self):
        self.commit({"dir/kept.rs": "fn kept() {}\n", "dir/torn file.rs": "fn torn() {}\n"})
        clean = self.verify()
        self.assertEqual(clean.returncode, 0, clean.stdout + clean.stderr)
        self.assertEqual(clean.stdout, "0 of 2 tracked files differ from the index\n")
        self.assertEqual(self.verify(cwd=self.repo / "dir").stdout, clean.stdout)

        torn = self.repo / "dir" / "torn file.rs"
        torn.write_bytes(bytes(torn.stat().st_size))
        failed = self.verify()
        self.assertEqual(failed.returncode, 1, failed.stdout + failed.stderr)
        self.assertRegex(
            failed.stdout,
            f"^1 of 2 tracked files differ from the index\nDIFFER dir/torn file.rs: index {BLOB}; "
            f"read {BLOB}, 13 bytes, 0 of them not NUL\n$",
        )

    def test_a_file_that_cannot_be_read_fails_and_the_rest_are_still_compared(self):
        self.commit({"a": "a\n", "m": "m\n", "z": "z\n"})
        (self.repo / "a").unlink()
        (self.repo / "a").symlink_to("z")
        (self.repo / "m").unlink()
        (self.repo / "m").mkdir()
        (self.repo / "z").unlink()
        failed = self.verify()
        self.assertEqual(failed.returncode, 1, failed.stdout + failed.stderr)
        self.assertRegex(
            failed.stdout,
            f"^3 of 3 tracked files differ from the index\n"
            f"DIFFER a: index {BLOB}; read not a regular file \\(l.*\\)\n"
            f"DIFFER m: index {BLOB}; read not a regular file \\(d.*\\)\n"
            f"DIFFER z: index {BLOB}; read No such file or directory\n$",
        )

    @unittest.skipIf(os.geteuid() == 0, "root reads a file of mode 000")
    def test_an_unreadable_file_is_named_and_the_file_after_it_is_not(self):
        self.commit({"m": "m\n", "z": "z\n"})
        (self.repo / "m").chmod(0)
        failed = self.verify()
        self.assertEqual(failed.returncode, 1, failed.stdout + failed.stderr)
        self.assertRegex(
            failed.stdout, f"^1 of 2 tracked files differ from the index\nDIFFER m: index {BLOB}; read Permission denied\n$"
        )

    def test_nothing_compared_is_a_failure(self):
        self.commit({"only": "x\n"})
        (self.repo / "only").unlink()
        self.assertEqual(self.verify().returncode, 1)
        subprocess.run(GIT + ["rm", "-q", "--cached", "only"], cwd=self.repo, check=True)
        empty = self.verify()
        self.assertEqual((empty.returncode, empty.stdout), (1, "no tracked files to compare\n"))
        self.assertNotEqual(self.verify(cwd=self.repo.parent).returncode, 0)

    def test_names_git_would_quote_are_read_as_they_are(self):
        self.commit({'tab\there "quoted" back\\slash': "x\n", "accent é": "y\n"})
        clean = self.verify()
        self.assertEqual((clean.returncode, clean.stdout), (0, "0 of 2 tracked files differ from the index\n"))

    def test_the_second_read_after_the_drop_is_reported_beside_the_first(self):
        self.commit({"kept": "kept\n", "torn": "torn\n"})
        (self.repo / "torn").write_bytes(bytes(5))
        same = self.verify("--drop", drop="true")
        self.assertEqual(same.returncode, 1, same.stdout + same.stderr)
        self.assertRegex(
            same.stdout,
            f"^1 of 2 tracked files differ from the index\npage-cache drop: done; the second read is below\n"
            f"DIFFER torn: index {BLOB}; read ({BLOB}), 5 bytes, 0 of them not NUL; "
            f"after the drop \\1, 5 bytes, 0 of them not NUL\n"
            f"1 of 2 tracked files differ from the index after the drop\n$",
        )

        back = self.verify("--drop", drop="printf 'torn\\n' > torn; printf lost > kept")
        self.assertEqual(back.returncode, 1, back.stdout + back.stderr)
        self.assertRegex(
            back.stdout,
            f"DIFFER kept: index ({BLOB}); read \\1, 5 bytes, 5 of them not NUL; after the drop {BLOB}, 4 bytes, .*\n"
            f"DIFFER torn: index ({BLOB}); read {BLOB}, 5 bytes, 0 of them not NUL; "
            f"after the drop \\2, 5 bytes, 5 of them not NUL\n"
            f"1 of 2 tracked files differ from the index after the drop\n$",
        )

        (self.repo / "torn").write_bytes(bytes(5))
        (self.repo / "kept").write_text("kept\n")
        failed = self.verify("--drop", drop="exit 7")
        self.assertEqual(failed.returncode, 1, failed.stdout + failed.stderr)
        self.assertIn("page-cache drop: FAILED with status 7; the second read may be from memory\n", failed.stdout)
        self.assertNotIn("drop", self.verify().stdout)

    def test_the_workflow_checks_before_the_tests_and_at_the_end(self):
        steps = WORKFLOW.read_text().split("      - name: ")[1:]
        names = [step.splitlines()[0] for step in steps]
        check = names.index("Tracked files still match the index")
        self.assertEqual(names[check + 1], "Run default workspace tests (main stays green)")
        self.assertEqual(names[-1], "At the end of the job, tracked files still match the index")
        self.assertIn("        if: always() && ", steps[-1])
        for step in (steps[check], steps[-1]):
            self.assertIn("        run: python3 .github/scripts/verify-tree.py --drop\n", step)


if __name__ == "__main__":
    unittest.main()
