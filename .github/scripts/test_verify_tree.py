import os
import resource
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).with_name("verify-tree.py")
_ACTIVE_WORKFLOW = Path(__file__).parents[1] / "workflows" / "ci.yml"
WORKFLOW = _ACTIVE_WORKFLOW if _ACTIVE_WORKFLOW.exists() else Path(__file__).parents[1] / "workflows" / "ci.yml.old"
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

    def verify(self, *args, cwd=None, drop=None, files=None):
        env = dict(os.environ, **({"VERIFY_TREE_DROP": drop} if drop is not None else {}))
        limit = (lambda: resource.setrlimit(resource.RLIMIT_NOFILE, (files, files))) if files else None
        return subprocess.run(
            [sys.executable, "-B", str(SCRIPT), *args],
            cwd=cwd or self.repo,
            env=env,
            capture_output=True,
            text=True,
            timeout=60,
            preexec_fn=limit,
        )

    def test_a_file_of_zeros_of_the_same_length_fails_by_name(self):
        self.commit({"top.rs": "fn top() {}\n", "dir/kept.rs": "fn kept() {}\n", "dir/torn file.rs": "fn torn() {}\n"})
        clean = self.verify()
        self.assertEqual(clean.returncode, 0, clean.stdout + clean.stderr)
        self.assertEqual(clean.stdout, "0 of 3 tracked files differ from the index\n")

        torn = self.repo / "dir" / "torn file.rs"
        torn.write_bytes(bytes(torn.stat().st_size))
        failed = self.verify()
        self.assertEqual(failed.returncode, 1, failed.stdout + failed.stderr)
        self.assertRegex(
            failed.stdout,
            f"^DIFFER 'dir/torn file.rs': index {BLOB}; read {BLOB}, 13 bytes, 0 of them not NUL\n"
            f"1 of 3 tracked files differ from the index\n$",
        )

        (self.repo / "top.rs").write_text("fn bottom() {}\n")
        below = self.verify(cwd=self.repo / "dir")
        self.assertEqual(below.returncode, 1, below.stdout + below.stderr)
        self.assertRegex(
            below.stdout,
            f"^DIFFER 'torn file.rs': .*\nDIFFER '../top.rs': index {BLOB}; read {BLOB}, 15 bytes, 15 of them not NUL\n"
            f"2 of 3 tracked files differ from the index\n$",
        )

    def test_whatever_replaced_a_file_is_named_and_the_rest_are_still_compared(self):
        self.commit({"a": "a\n", "f": "f\n", "m": "m\n", "z": "z\n"})
        for name in "afmz":
            (self.repo / name).unlink()
        (self.repo / "a").symlink_to("z")
        os.mkfifo(self.repo / "f")
        (self.repo / "m").mkdir()
        failed = self.verify()
        self.assertEqual(failed.returncode, 1, failed.stdout + failed.stderr)
        self.assertRegex(
            failed.stdout,
            f"^DIFFER 'a': index {BLOB}; read a symbolic link\n"
            f"DIFFER 'f': index {BLOB}; read not a regular file \\(p.*\\)\n"
            f"DIFFER 'm': index {BLOB}; read not a regular file \\(d.*\\)\n"
            f"DIFFER 'z': index {BLOB}; read No such file or directory\n"
            f"4 of 4 tracked files differ from the index\n$",
        )

    def test_many_replaced_files_do_not_use_up_the_descriptors_the_rest_need(self):
        names = [f"d{i:02}" for i in range(40)]
        self.commit({name: "x\n" for name in names} | {"z": "z\n"})
        for name in names:
            (self.repo / name).unlink()
            (self.repo / name).mkdir()
        failed = self.verify("--drop", drop="true", files=32)
        self.assertEqual(failed.returncode, 1, failed.stdout + failed.stderr)
        self.assertEqual(failed.stdout.count("read not a regular file (d"), 80, failed.stdout)
        self.assertNotIn("'z'", failed.stdout)
        self.assertIn("\n40 of 41 tracked files differ from the index in the second read\n", failed.stdout)

    @unittest.skipIf(os.geteuid() == 0, "root reads a file of mode 000")
    def test_an_unreadable_file_is_named_and_the_file_after_it_is_not(self):
        self.commit({"m": "m\n", "z": "z\n"})
        (self.repo / "m").chmod(0)
        failed = self.verify()
        self.assertEqual(failed.returncode, 1, failed.stdout + failed.stderr)
        self.assertRegex(
            failed.stdout, f"^DIFFER 'm': index {BLOB}; read Permission denied\n1 of 2 tracked files differ from the index\n$"
        )

    def test_nothing_compared_is_a_failure(self):
        self.commit({"only": "x\n"})
        (self.repo / "only").unlink()
        self.assertEqual(self.verify().returncode, 1)
        subprocess.run(GIT + ["rm", "-q", "--cached", "only"], cwd=self.repo, check=True)
        empty = self.verify()
        self.assertEqual((empty.returncode, empty.stdout), (1, "no tracked files to compare\n"))
        self.assertNotEqual(self.verify(cwd=self.repo.parent).returncode, 0)

    def test_a_name_is_read_as_it_is_and_printed_on_one_line(self):
        odd = 'tab\there "quoted" back\\slash new\nline'
        self.commit({odd: "x\n", "accent \u00e9": "y\n"})
        clean = self.verify()
        self.assertEqual((clean.returncode, clean.stdout), (0, "0 of 2 tracked files differ from the index\n"))
        (self.repo / odd).write_bytes(bytes(2))
        failed = self.verify()
        self.assertEqual(failed.returncode, 1, failed.stdout + failed.stderr)
        self.assertRegex(
            failed.stdout,
            f"^DIFFER 'tab\\\\there \"quoted\" back\\\\\\\\slash new\\\\nline': index {BLOB}; read {BLOB}, 2 bytes, .*\n"
            f"1 of 2 tracked files differ from the index\n$",
        )

    def test_the_first_read_is_printed_before_the_drop_and_the_second_after_it(self):
        self.commit({"kept": "kept\n", "torn": "torn\n"})
        first = f"DIFFER 'torn': index ({BLOB}); read ({BLOB}), 5 bytes, 0 of them not NUL\n1 of 2 tracked files differ from the index\n"
        requested = "page-cache drop: requested; the second read follows\n"

        (self.repo / "torn").write_bytes(bytes(5))
        same = self.verify("--drop", drop="echo dropping")
        self.assertEqual(same.returncode, 1, same.stdout + same.stderr)
        self.assertRegex(
            same.stdout,
            f"^{first}dropping\n{requested}SECOND 'torn': index \\1; read \\2, 5 bytes, 0 of them not NUL\n"
            f"1 of 2 tracked files differ from the index in the second read\n$",
        )

        back = self.verify("--drop", drop="printf 'torn\\n' > torn")
        self.assertEqual(back.returncode, 1, back.stdout + back.stderr)
        self.assertRegex(
            back.stdout,
            f"^{first}{requested}SECOND 'torn': index \\1; read \\1, 5 bytes, 5 of them not NUL\n"
            f"0 of 2 tracked files differ from the index in the second read\n$",
        )

        (self.repo / "torn").write_bytes(bytes(5))
        other = self.verify("--drop", drop="printf lost > kept")
        self.assertEqual(other.returncode, 1, other.stdout + other.stderr)
        self.assertRegex(
            other.stdout,
            f"^{first}{requested}SECOND 'kept': index {BLOB}; read {BLOB}, 4 bytes, 4 of them not NUL\n"
            f"SECOND 'torn': index \\1; read \\2, 5 bytes, 0 of them not NUL\n"
            f"2 of 2 tracked files differ from the index in the second read\n$",
        )

        (self.repo / "kept").write_text("kept\n")
        failed = self.verify("--drop", drop="exit 7")
        self.assertEqual(failed.returncode, 1, failed.stdout + failed.stderr)
        self.assertRegex(
            failed.stdout,
            f"^{first}page-cache drop: FAILED with status 7; the second read may be from memory\nSECOND 'torn': .*\n"
            f"1 of 2 tracked files differ from the index in the second read\n$",
        )
        self.assertRegex(self.verify(drop="exit 9").stdout, f"^{first}$")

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
