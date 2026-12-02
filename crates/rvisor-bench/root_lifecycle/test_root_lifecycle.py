"""Tests for the root-disk lifecycle workload: the image layout, the guest probe and the SDK driver.

The driver's tests run it against a stand-in `rvisor` module whose sandboxes are directory trees and
whose `exec` runs the real probe with the host's tools, so they need Linux (`stat -c`, `cp -a`).
"""

from __future__ import annotations

import hashlib
import io
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tarfile
import tempfile
import types
import unittest

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))

import layout  # noqa: E402
import report  # noqa: E402
import workload  # noqa: E402

LINUX = sys.platform == "linux"
EPOCH = 1_700_000_000
FILES = 40


def _small_corpus(directory: Path, *, links: bool = True) -> tuple[Path, dict]:
    """A 40-file tree in the shape and manifest format of `rvisor-image`'s `root-disk-corpus`."""

    def path(i: int) -> str:
        if i == FILES - 3:
            return "names/" + "n" * 255
        if i == FILES - 2:
            return "names/space and \u00e9"
        if i == FILES - 1:
            return "deep/l01/l02/leaf"
        return f"nested/d00/f{i:07d}" if i < 24 else f"wide/w000/f{i:07d}"

    raw = io.BytesIO()
    described, dirs, total = [], set(), 0
    with tarfile.open(fileobj=raw, mode="w", format=tarfile.GNU_FORMAT) as tar:

        def add(name: str, kind: bytes, mode: int, mtime: int, owner: int = 0, data: bytes = b"", target: str = "") -> None:
            parent = name.rpartition("/")[0]
            if parent and parent not in dirs:
                dirs.add(parent)
                add(parent, tarfile.DIRTYPE, 0o755, EPOCH)
            info = tarfile.TarInfo(name)
            info.type, info.mode, info.mtime, info.uid, info.gid, info.linkname = kind, mode, mtime, owner, owner, target
            info.size = len(data)
            tar.addfile(info, io.BytesIO(data) if data else None)

        add("nested/d00/link", tarfile.SYMTYPE, 0o777, EPOCH, target="f0000000")
        for i in range(FILES):
            data = f"file {i}\n".encode() + bytes((i * 7 + j) % 251 for j in range(100 + i))
            mode, owner = (0o644, 0o755, 0o600, 0o444)[i % 4], 1000 if i % 8 == 3 else 0
            add(path(i), tarfile.REGTYPE, mode, EPOCH + i, owner, data)
            total += len(data)
            record = {"index": i, "path": path(i), "size": len(data), "sha256": hashlib.sha256(data).hexdigest(), "mode": mode,
                      "uid": owner, "gid": owner, "mtime": EPOCH + i, "nlink": 2 if i == 0 else 1, "xattr": False}
            if i == 0:
                add("links/h0000000", tarfile.LNKTYPE, mode, EPOCH, target=path(0))
                if links:
                    record["link_name"] = "links/h0000000"
            described.append(record)
    tar_path = directory / "files-40.tar"
    tar_path.write_bytes(raw.getvalue())
    manifest = {
        "format": workload.MANIFEST_FORMAT, "name": "files-40", "seed": 7, "regular_files": FILES, "directories": len(dirs),
        "symlinks": 1, "hard_link_names": 1, "total_file_bytes": total, "tar_bytes": len(raw.getvalue()),
        "tar_sha256": hashlib.sha256(raw.getvalue()).hexdigest(), "xattr_name": "user.rvisor.corpus",
        "first": described[0], "middle": described[FILES // 2], "last": described[-1], "sample": described[1:-1],
    }
    if links:
        manifest["symlink"] = {"path": "nested/d00/link", "target": "f0000000"}
    return tar_path, manifest


class LayoutTests(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = Path(tempfile.mkdtemp(prefix="rvroot-layout-"))
        self.addCleanup(shutil.rmtree, self.tmp, ignore_errors=True)
        self.tar, self.manifest = _small_corpus(self.tmp)

    def blob(self, out: Path, descriptor: dict) -> bytes:
        data = (out / "blobs" / "sha256" / descriptor["digest"].removeprefix("sha256:")).read_bytes()
        self.assertEqual((f"sha256:{hashlib.sha256(data).hexdigest()}", len(data)), (descriptor["digest"], descriptor["size"]))
        return data

    def test_corpus_tar_is_the_first_layer_unchanged_and_the_tools_are_the_second(self) -> None:
        out = self.tmp / "layout"
        budgets = layout.write_layout(self.tar, self.manifest, b"tool", out, "x86_64")
        self.assertEqual(json.loads((out / "oci-layout").read_text(encoding="utf-8")), {"imageLayoutVersion": "1.0.0"})
        (descriptor,) = json.loads((out / "index.json").read_text(encoding="utf-8"))["manifests"]
        self.assertEqual(descriptor["platform"], {"architecture": "amd64", "os": "linux"})
        image = json.loads(self.blob(out, descriptor))
        config = json.loads(self.blob(out, image["config"]))
        corpus_layer, tools_layer = image["layers"]
        self.assertEqual(corpus_layer["digest"], "sha256:" + self.manifest["tar_sha256"])
        self.assertEqual(self.blob(out, corpus_layer), self.tar.read_bytes())
        self.assertEqual(config["rootfs"]["diff_ids"], [corpus_layer["digest"], tools_layer["digest"]])
        self.assertEqual(config["config"]["Cmd"], ["/bin/busybox", "sleep", "86400"])
        with tarfile.open(fileobj=io.BytesIO(self.blob(out, tools_layer))) as tar:
            members = {m.name: m for m in tar}
            self.assertEqual((tar.extractfile(members["bin/busybox"]).read(), members["bin/busybox"].mode), (b"tool", 0o755))
            self.assertEqual({n for n, m in members.items() if m.isdir()}, {"bin", "dev", "proc", "sys", "root", "tmp"})
        with tarfile.open(self.tar) as tar:
            entries = len(tar.getmembers())
        self.assertEqual(budgets["max-layer-entries"], entries + len(members))
        self.assertEqual(budgets["max-total-uncompressed-bytes"], corpus_layer["size"] + tools_layer["size"])
        self.assertEqual(layout.tools_layer(b"tool"), layout.tools_layer(b"tool"))

    def test_a_tar_that_is_not_the_manifests_is_refused_before_anything_is_written(self) -> None:
        out = self.tmp / "layout"
        with self.assertRaisesRegex(ValueError, "is not the tar its manifest describes"):
            layout.write_layout(self.tar, self.manifest | {"tar_sha256": "0" * 64}, b"tool", out, "x86_64")
        self.assertFalse(out.exists())

    def test_cli_prints_the_import_budgets_and_refuses_an_existing_directory(self) -> None:
        (self.tmp / "manifest.json").write_text(json.dumps(self.manifest), encoding="utf-8")
        (self.tmp / "busybox").write_bytes(b"tool")
        args = [sys.executable, "-B", str(HERE / "layout.py"), str(self.tar), str(self.tmp / "manifest.json"),
                "--busybox", str(self.tmp / "busybox"), "--out", str(self.tmp / "layout"), "--machine", "aarch64"]
        first = subprocess.run(args, capture_output=True, text=True)
        self.assertEqual(first.returncode, 0, first.stderr)
        self.assertRegex(first.stdout, r"^--max-layer-entries \d+ --max-total-inodes \d+ "
                                       r"--max-layer-uncompressed-bytes \d+ --max-total-uncompressed-bytes \d+\n$")
        self.assertNotEqual(subprocess.run(args, capture_output=True, text=True).returncode, 0)


class ExpectationTests(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = Path(tempfile.mkdtemp(prefix="rvroot-expect-"))
        self.addCleanup(shutil.rmtree, self.tmp, ignore_errors=True)
        _, self.manifest = _small_corpus(self.tmp)

    def test_state_lines_parse_and_differences_name_the_field(self) -> None:
        text = "F\t/a b\t" + "0" * 64 + "\t644 0 0 12 1 1700000000 77\nL\t/b\tx y\t-\nM\t/c\nO\t/d\n"
        state = workload.parse_state(text)
        self.assertEqual(state["/a b"], {"kind": "file", "sha256": "0" * 64, "mode": 0o644, "uid": 0, "gid": 0,
                                          "size": 12, "nlink": 1, "mtime": 1_700_000_000, "inode": 77})
        self.assertEqual((state["/b"], state["/c"], state["/d"]),
                         ({"kind": "symlink", "target": "x y", "resolves_to": "-"}, {"kind": "missing"}, {"kind": "other"}))
        self.assertEqual(workload.differences(state, state), [])
        wrong = workload.differences({"/a b": state["/a b"] | {"mode": 0o600}, "/c": {"kind": "file"}, "/e": {"kind": "missing"}}, state)
        self.assertEqual(wrong, ["/a b: mode expected 384 got 420", "/c: kind expected 'file' got 'missing'", "/e: not reported"])
        for bad in ("X\t/a\n", "F\t/a\tdigest\n", "L\t/a\ttarget\n", "M\t/a\textra\n"):
            with self.assertRaises(ValueError):
                workload.parse_state(bad)

    def test_untouched_root_is_every_described_file_under_each_name_and_the_symlink(self) -> None:
        expected = workload.expected_from_manifest(self.manifest)
        self.assertEqual(len(expected), FILES + 2)
        self.assertEqual(expected["/links/h0000000"], expected["/nested/d00/f0000000"])
        self.assertEqual(expected["/nested/d00/link"],
                         {"kind": "symlink", "target": "f0000000", "resolves_to": self.manifest["first"]["sha256"]})
        self.assertEqual(workload.same_inode(self.manifest), [("/nested/d00/f0000000", "/links/h0000000")])
        first = self.manifest["first"]
        for target, leads_to in (("../../links/h0000000", first), ("/nested/d00/f0000000", first), ("/links/../links/h0000000", first),
                                 ("nowhere", None), ("../../../nested/d00/f0000000", None), ("/etc/hostname", None)):
            elsewhere = self.manifest | {"symlink": {"path": "nested/d00/link", "target": target}}
            self.assertIs(workload.symlink_leads_to(elsewhere), leads_to, target)
        self.assertEqual(workload.expected_from_manifest(elsewhere)["/nested/d00/link"], {"kind": "symlink", "target": "/etc/hostname"})
        _, bare = _small_corpus(self.tmp, links=False)
        self.assertEqual((len(workload.expected_from_manifest(bare)), workload.same_inode(bare)), (FILES, []))

    def test_two_mutations_touch_different_plain_files_and_know_the_state_before(self) -> None:
        one = workload.mutation(self.manifest, "pabcdef01", set())
        two = workload.mutation(self.manifest, "a12345678", one.used)
        self.assertEqual((len(one.used), len(two.used), one.used & two.used), (5, 5, set()))
        by_path = {r["path"]: r for r in workload.records(self.manifest)}
        for path in one.used | two.used:
            record = by_path[path]
            self.assertEqual((record["nlink"], record["mode"] & 0o200), (1, 0o200), path)
            self.assertFalse(path.startswith(("names/", "deep/")), path)
        self.assertEqual(set(one.before), set(one.after))
        self.assertEqual(sum(1 for r in one.before.values() if r["kind"] == "file"), 5)
        self.assertEqual(sum(1 for r in one.after.values() if r["kind"] == "missing"), 2)
        self.assertEqual((one.args[0], len(one.args), len(set(one.args))), ("pabcdef01", 7, 7))
        self.assertEqual(one.args[1], one.args[2].rpartition("/")[0] + "/new.pabcdef01")
        self.assertEqual(one.args[4], one.overwritten)
        self.assertEqual(one.pair, (one.args[5], one.args[5] + ".link"))
        self.assertNotIn("sha256", one.after[one.overwritten])
        self.assertNotIn("mtime", one.after[one.overwritten])
        self.assertEqual(workload.mutation(self.manifest, "pabcdef01", set()).args, one.args)

    def test_the_file_the_symlink_leads_to_is_never_changed(self) -> None:
        picked = workload.mutation(self.manifest, "pabcdef01", set()).overwritten
        directory, _, name = picked.rpartition("/")
        led_to = self.manifest | {"symlink": {"path": directory.lstrip("/") + "/link", "target": name}}
        self.assertEqual(workload.symlink_leads_to(led_to)["path"], picked.lstrip("/"))
        self.assertNotIn(picked.lstrip("/"), workload.mutation(led_to, "pabcdef01", set()).used)

    def test_too_few_plain_files_is_an_error(self) -> None:
        with self.assertRaisesRegex(RuntimeError, "too few plain files"):
            workload.mutation(self.manifest | {"sample": self.manifest["sample"][:3]}, "p1", set())

    def test_another_manifest_format_is_refused(self) -> None:
        (self.tmp / "m.json").write_text(json.dumps(self.manifest | {"format": "other/1"}), encoding="utf-8")
        with self.assertRaises(SystemExit):
            workload.main(["--manifest", str(self.tmp / "m.json"), "--spec-digest", "s", "--image-digest", "i",
                           "--layout", "x", "--out", str(self.tmp / "rows.jsonl")])
        self.assertFalse((self.tmp / "rows.jsonl").exists())


def _fake_rvisor(tar_path: Path, work: Path, *, shared_clone: bool = False, read_only: bool = False,
                 extra_api: bool = False, split_links: bool | str = False, blind_links: bool = False, copy_up: str = ""):
    """A stand-in SDK: a sandbox is a directory, exec runs the probe on it, a snapshot is a copy.

    `copy_up` is the first letter of a mutation's tag: after that mutation the two names its hardlink
    step made are two inodes, and each still reports two links."""
    counter = iter(range(1_000_000))
    state = {"sandboxes": [], "deleted": [], "closed": False}

    class Result:
        def __init__(self, proc):
            self.stdout, self.stderr, self.exit_code = proc.stdout, proc.stderr, proc.returncode

    class Snapshot:
        def __init__(self, root: Path, mode: str):
            self.root, self.mode, self.manifest_digest = root, mode, hashlib.sha256(str(root).encode()).hexdigest()

    class Sandbox:
        def __init__(self, root: Path):
            self.root, self.id, self.alive = root, f"job-{next(counter)}", True
            state["sandboxes"].append(self)

        @classmethod
        def create(cls, **kwargs):
            state["create"] = kwargs
            root = work / f"root-{next(counter)}"
            root.mkdir()
            subprocess.run(["tar", "-xpf", str(tar_path), "-C", str(root)], check=True)
            return cls(root)

        @classmethod
        def clone(cls, snapshot, **_):
            if shared_clone:
                return cls(snapshot.root)
            root = work / f"root-{next(counter)}"
            split = split_links is True or split_links == snapshot.mode
            subprocess.run(["cp", "-a", *(["--no-preserve=links"] if split else []), str(snapshot.root), str(root)], check=True)
            return cls(root)

        def exec(self, *argv, timeout=None):
            assert self.alive and argv[:3] == ("/bin/busybox", "sh", "-c"), argv[:3]
            if read_only and argv[5] in ("write-check", "mutate"):
                return Result(subprocess.CompletedProcess(argv, 3, "write_check=create_failed\n", "Read-only file system\n"))
            env = dict(os.environ, PROBE_ROOT=str(self.root))
            proc = subprocess.run(["sh", "-c", *argv[3:]], env=env, capture_output=True, text=True, timeout=timeout)
            if copy_up and argv[5] == "mutate" and argv[6].startswith(copy_up) and proc.returncode == 0:
                name = self.root / argv[11].lstrip("/")
                link = name.with_name(name.name + ".link")
                link.unlink()
                subprocess.run(["cp", "-a", str(name), str(link)], check=True)
                for path in (name, link):
                    os.link(path, self.root / f".spare-{next(counter)}")
            if blind_links and argv[5] == "state":
                # The link keeps its text and nothing can be read through it.
                proc.stdout = "".join(line.rpartition("\t")[0] + "\t-\n" if line.startswith("L\t") else line
                                      for line in proc.stdout.splitlines(keepends=True))
            return Result(proc)

        def snapshot(self, *, mode):
            root = work / f"snap-{next(counter)}"
            subprocess.run(["cp", "-a", str(self.root), str(root)], check=True)
            if mode == "stop":
                self.alive = False
            return Snapshot(root, mode)

        def terminate(self, grace_ms=0):
            self.alive = False

        def wait(self, timeout=None, poll_interval=None):
            return None

    class Client:
        def __init__(self, url):
            state["url"] = url

        def delete_snapshot(self, digest):
            state["deleted"].append(digest)

        def close(self):
            state["closed"] = True

    if extra_api:
        Sandbox.snapshot_directory = lambda self, path: None
    module = types.ModuleType("rvisor")
    module.Client, module.Sandbox, module.Image = Client, Sandbox, type("Image", (), {})
    return module, state


@unittest.skipUnless(LINUX, "runs the guest probe with GNU or busybox tools")
class LifecycleTests(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = Path(tempfile.mkdtemp(prefix="rvroot-test-"))
        self.addCleanup(shutil.rmtree, self.tmp, ignore_errors=True)
        self.tar, self.manifest = _small_corpus(self.tmp)
        (self.tmp / "manifest.json").write_text(json.dumps(self.manifest), encoding="utf-8")
        # An unprivileged test cannot give files to another owner.
        self.addCleanup(setattr, workload, "CHECKED_FIELDS", workload.CHECKED_FIELDS)
        if os.geteuid() != 0:
            workload.CHECKED_FIELDS = tuple(f for f in workload.CHECKED_FIELDS if f not in ("uid", "gid"))
        self.addCleanup(os.environ.pop, "RVISOR_API_URL", None)
        os.environ["RVISOR_API_URL"] = "http://stand-in"

    def run_workload(self, **fake) -> tuple[int, list[dict], dict]:
        module, state = _fake_rvisor(self.tar, self.tmp, **fake)
        self.addCleanup(sys.modules.pop, "rvisor", None)
        sys.modules["rvisor"] = module
        out = self.tmp / f"rows-{len(list(self.tmp.glob('rows-*')))}.jsonl"
        rc = workload.main([
            "--manifest", str(self.tmp / "manifest.json"), "--spec-digest", "s" * 64, "--image-digest", "i" * 64,
            "--layout", "stand-in", "--repeats", "1", "--out", str(out),
        ])
        return rc, [json.loads(line) for line in out.read_text(encoding="utf-8").splitlines()], state

    def test_a_correct_runtime_passes_every_check_and_is_cleaned_up(self) -> None:
        rc, rows, state = self.run_workload()
        failed = [r for r in rows if r.get("ok") is False]
        self.assertEqual((rc, failed), (0, []))
        checks = [(r["check"], r.get("who")) for r in rows if r["kind"] == "check"]
        self.assertEqual(checks, [
            ("first_middle_last", "parent"), ("sample_matches_manifest", "parent"), ("root_is_writable", "parent"),
            ("parent_has_its_changes", "parent"),
            ("clone_has_parent_tree", "clone_a"), ("root_is_writable", "clone_a"),
            ("clone_has_parent_tree", "clone_b"), ("root_is_writable", "clone_b"),
            ("clone_a_has_its_changes", "clone_a"),
            ("unchanged_by_sibling_writes", "parent"), ("unchanged_by_sibling_writes", "clone_b"),
            ("stop_restore_has_parent_tree", "from_stop"), ("root_is_writable", "from_stop"),
        ])
        sample = next(r for r in rows if r.get("check") == "sample_matches_manifest")
        self.assertEqual(sample["paths"], FILES + 2)
        self.assertEqual({r["what"] for r in rows if r["kind"] == "unavailable"},
                         {"directory_snapshot", "filesystem_capture", "sdk_image_build", "restore_on_fresh_worker", "xattr_check"})
        phases = [(r["phase"], r.get("who")) for r in rows if r["kind"] == "phase"]
        for needed in [("create", None), ("create_to_first_exec", None), ("first_corpus_bytes", None), ("snapshot_fork", None),
                       ("restore", "clone_a"), ("restore_to_first_exec", "clone_b"), ("snapshot_stop", None), ("restore", "from_stop")]:
            self.assertIn(needed, phases)
        self.assertTrue(all(r["wall_ms"] >= 0 for r in rows if r["kind"] == "phase"))
        self.assertTrue(all((r["corpus"], r["runtime"], r["layout"]) == ("files-40", "rvisor", "stand-in") for r in rows))
        writable = next(r for r in rows if r.get("check") == "root_is_writable")
        self.assertRegex(writable["answer"], r"^write_check=ok flush=(fsync|sync)$")
        self.assertTrue(writable["root_mount"])
        injected = next(r for r in rows if r["kind"] == "injected")
        self.assertEqual((sorted(injected["files"]), injected["same_everywhere"]), (["clone_a", "clone_b", "parent"], True))
        self.assertEqual(rows[-1], rows[-1] | {"kind": "complete", "ok": True, "failed_rows": 0})
        self.assertEqual(rows[-2] | {"kind": "cleanup", "ok": True}, rows[-2])
        self.assertEqual((len(state["sandboxes"]), any(s.alive for s in state["sandboxes"]), len(state["deleted"]), state["closed"]),
                         (4, False, 2, True))
        self.assertFalse({"argv", "env", "tty"} & set(state["create"]))
        table = report.summarize(rows)
        self.assertIn("corpus files-40 (40 files,", table)
        self.assertIn("repeats: 1 complete of 1 asked, 1 with every check passing", table)
        self.assertRegex(table, r"restore \(clone_a\) +1 +\d")
        self.assertIn("unchanged_by_sibling_writes (clone_b)", table)
        self.assertIn("unavailable: directory_snapshot: no SDK call captures one directory", table)
        self.assertIn("root mount (parent, repeat 1): ", table)
        self.assertNotIn("FAILED", table)
        self.assertEqual((state["create"]["spec_digest"], state["create"]["runtime"]), ("s" * 64, "rvisor"))

    def test_a_clone_that_shares_its_parents_tree_fails_isolation(self) -> None:
        rc, rows, _ = self.run_workload(shared_clone=True)
        self.assertEqual(rc, 1)
        failed = {(r.get("check"), r.get("who")) for r in rows if r.get("ok") is False and r["kind"] == "check"}
        self.assertIn(("unchanged_by_sibling_writes", "clone_b"), failed)
        self.assertEqual(rows[-1]["ok"], False)
        table = report.summarize(rows)
        self.assertIn("repeats: 1 complete of 1 asked, 0 with every check passing", table)
        self.assertIn("FAILED repeat 1 unchanged_by_sibling_writes clone_b: ", table)

    def test_a_clone_whose_hard_links_became_copies_fails(self) -> None:
        rc, rows, _ = self.run_workload(split_links=True)
        self.assertEqual(rc, 1)
        row = next(r for r in rows if r.get("check") == "clone_has_parent_tree")
        # Four names with one link where two were expected, and two pairs that are not one inode.
        self.assertEqual((row["ok"], row["mismatches"]), (False, 6))
        self.assertIn("/nested/d00/f0000000 and /links/h0000000: not one inode", row["first"])

    def failed_checks(self, rows: list[dict]) -> dict[tuple[str, str], list[str]]:
        return {(r["check"], r["who"]): r["first"] for r in rows if r["kind"] == "check" and r["ok"] is False}

    def test_a_copy_up_that_breaks_the_parents_new_hard_link_fails_wherever_that_tree_is_checked(self) -> None:
        rc, rows, _ = self.run_workload(copy_up="p")
        self.assertEqual(rc, 1)
        failed = self.failed_checks(rows)
        self.assertEqual(set(failed), {
            ("parent_has_its_changes", "parent"), ("clone_has_parent_tree", "clone_a"), ("clone_has_parent_tree", "clone_b"),
            ("unchanged_by_sibling_writes", "parent"), ("unchanged_by_sibling_writes", "clone_b"),
            ("stop_restore_has_parent_tree", "from_stop"),
        })
        # Both names still report two links, so the inode is the only thing that tells.
        (only,) = {tuple(first) for first in failed.values()}
        self.assertRegex(only[0], r"^(/\S+) and \1\.link: not one inode$")
        self.assertEqual(len(only), 1)

    def test_a_copy_up_that_breaks_a_clones_new_hard_link_fails_in_that_clone_only(self) -> None:
        rc, rows, _ = self.run_workload(copy_up="a")
        self.assertEqual(rc, 1)
        ((where, first),) = self.failed_checks(rows).items()
        self.assertEqual((where, len(first)), (("clone_a_has_its_changes", "clone_a"), 1))
        self.assertRegex(first[0], r"^(/\S+) and \1\.link: not one inode$")

    def test_a_stop_restore_whose_hard_links_became_copies_fails(self) -> None:
        rc, rows, _ = self.run_workload(split_links="stop")
        self.assertEqual(rc, 1)
        by_check = {r["check"]: r for r in rows if r["kind"] == "check"}
        self.assertEqual([by_check[c]["ok"] for c in ("clone_has_parent_tree", "unchanged_by_sibling_writes")], [True, True])
        row = by_check["stop_restore_has_parent_tree"]
        # Each of the four names has one link where two were expected, and neither pair is one inode:
        # the corpus's two names and the two the parent's own hardlink step left.
        self.assertEqual((row["ok"], row["mismatches"]), (False, 6))
        self.assertIn("/nested/d00/f0000000 and /links/h0000000: not one inode", row["first"])

    def test_a_symlink_that_keeps_its_text_and_leads_nowhere_fails(self) -> None:
        rc, rows, _ = self.run_workload(blind_links=True)
        self.assertEqual(rc, 1)
        row = next(r for r in rows if r.get("check") == "sample_matches_manifest")
        self.assertEqual((row["ok"], row["first"]),
                         (False, [f"/nested/d00/link: resolves_to expected {self.manifest['first']['sha256']!r} got '-'"]))

    def test_a_manifest_without_link_records_says_so_and_checks_the_rest(self) -> None:
        self.tar, self.manifest = _small_corpus(self.tmp, links=False)
        (self.tmp / "manifest.json").write_text(json.dumps(self.manifest), encoding="utf-8")
        rc, rows, _ = self.run_workload()
        self.assertEqual((rc, [r for r in rows if r.get("ok") is False]), (0, []))
        self.assertLessEqual({"symlink_check", "hard_link_check"}, {r["what"] for r in rows if r["kind"] == "unavailable"})
        self.assertEqual(next(r for r in rows if r.get("check") == "sample_matches_manifest")["paths"], FILES)

    def test_a_read_only_root_is_a_failed_row_not_a_boot(self) -> None:
        rc, rows, state = self.run_workload(read_only=True)
        self.assertEqual(rc, 1)
        writable = next(r for r in rows if r.get("check") == "root_is_writable")
        self.assertEqual(writable["ok"], False)
        self.assertIn("write_check=create_failed", writable["answer"])
        self.assertEqual(rows[-1]["ok"], False)
        self.assertFalse(any(s.alive for s in state["sandboxes"]))

    def test_an_sdk_call_that_appears_stops_the_row_from_saying_unavailable(self) -> None:
        rc, rows, _ = self.run_workload(extra_api=True)
        self.assertEqual(rc, 1)
        self.assertNotIn("directory_snapshot", {r.get("what") for r in rows if r["kind"] == "unavailable"})
        row = next(r for r in rows if r.get("check") == "directory_snapshot")
        self.assertEqual((row["ok"], row["answer"]), (False, "Sandbox.snapshot_directory exists and this workload does not exercise it"))

    def test_probe_refuses_an_unknown_command(self) -> None:
        proc = subprocess.run(["sh", "-c", workload.PROBE, "probe", "nope"], capture_output=True, text=True,
                              env=dict(os.environ, PROBE_ROOT=str(self.tmp)))
        self.assertEqual((proc.returncode, proc.stdout), (2, ""))


if __name__ == "__main__":
    unittest.main()
