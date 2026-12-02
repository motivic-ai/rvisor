"""One root-disk lifecycle through the Python SDK, every result checked inside the guest.

Start a sandbox from an image holding a corpus (the `root-disk-corpus` example of `rvisor-image`),
read it, write to its root, change it, snapshot it, restore clones, and check that each clone has
the parent's tree and that writes in one are seen by no other. Rows go to a JSONL file; a step that fails its check is a row with
`ok: false` and makes the exit status 1. What the SDK cannot do is a row that says `unavailable`.
"""

from __future__ import annotations

import argparse
from contextlib import contextmanager
from dataclasses import dataclass
import hashlib
import json
import os
from pathlib import Path
import platform
import posixpath
import random
import sys
import time
import uuid

HERE = Path(__file__).resolve().parent
PROBE = (HERE / "probe.sh").read_text(encoding="utf-8")
BUSYBOX = "/bin/busybox"
MANIFEST_FORMAT = "rvisor-root-disk-corpus/1"
MUTATED_MTIME = 1_600_000_000
# What is compared for a regular file. The tests drop ownership when they cannot chown.
CHECKED_FIELDS = ("sha256", "mode", "uid", "gid", "size", "nlink", "mtime")
# Files a runtime may put into the guest's root itself; reported for parent and clone, not judged.
INJECTED = ("/etc/resolv.conf", "/etc/hosts", "/etc/hostname")
# (row, attribute that would provide it, on which SDK class, where it is tracked)
SDK_GAPS = (
    ("directory_snapshot", "Sandbox", "snapshot_directory", "no SDK call captures one directory; see #1971"),
    ("filesystem_capture", "Sandbox", "snapshot_filesystem", "no SDK call captures the root without memory; see #1971"),
    ("sdk_image_build", "Image", "build", "an image recipe is assembled but never submitted; #1366, #1659"),
)
# One-off entries of the corpus that a change would spoil for the checks that follow.
KEPT_AS_THEY_ARE = ("names/", "deep/")


class Rows:
    def __init__(self, out, common: dict):
        self.out, self.common, self.failed = out, common, 0

    def emit(self, kind: str, **values) -> None:
        if values.get("ok") is False:
            self.failed += 1
        self.out.write(json.dumps({"kind": kind, **self.common, **values}) + "\n")
        self.out.flush()

    @contextmanager
    def phase(self, name: str, **values):
        start = time.monotonic_ns()
        yield
        self.emit("phase", phase=name, wall_ms=(time.monotonic_ns() - start) / 1e6, **values)


def probe(sandbox, *args: str, timeout: float = 300) -> str:
    result = sandbox.exec(BUSYBOX, "sh", "-c", PROBE, "probe", *args, timeout=timeout)
    if result.exit_code != 0:
        raise RuntimeError(
            f"probe {args[0]} exited {result.exit_code}: {result.stdout[-300:]!r} {result.stderr[-300:]!r}"
        )
    return result.stdout


def parse_state(text: str) -> dict[str, dict]:
    """The probe's `state` lines as path -> record."""
    out: dict[str, dict] = {}
    for line in text.splitlines():
        kind, path, *rest = line.split("\t")
        if kind == "F" and len(rest) == 2:
            mode, uid, gid, size, nlink, mtime, inode = rest[1].split(" ")
            out[path] = {"kind": "file", "sha256": rest[0], "mode": int(mode, 8), "uid": int(uid), "gid": int(gid),
                         "size": int(size), "nlink": int(nlink), "mtime": int(mtime), "inode": int(inode)}
        elif kind == "L" and len(rest) == 2:
            out[path] = {"kind": "symlink", "target": rest[0], "resolves_to": rest[1]}
        elif kind in ("M", "O") and not rest:
            out[path] = {"kind": "missing" if kind == "M" else "other"}
        else:
            raise ValueError(f"unreadable probe line: {line!r}")
    return out


def records(manifest: dict) -> list[dict]:
    """The files the manifest describes: first, middle, last, then the sample, each once."""
    seen: set[str] = set()
    every = (manifest["first"], manifest["middle"], manifest["last"], *manifest["sample"])
    return [r for r in every if not (r["path"] in seen or seen.add(r["path"]))]


def _file(rec: dict) -> dict:
    return {"kind": "file", **{k: rec[k] for k in CHECKED_FIELDS}}


def symlink_leads_to(manifest: dict) -> dict | None:
    """The described file the manifest's symlink leads to, if it is one of them."""
    link = manifest.get("symlink")
    if not link:
        return None
    # An absolute target is read from the guest's root, which is where the manifest's paths start.
    path = posixpath.normpath(posixpath.join(posixpath.dirname(link["path"]), link["target"])).lstrip("/")
    return next((r for r in records(manifest) if path in (r["path"], r.get("link_name"))), None)


def expected_from_manifest(manifest: dict) -> dict[str, dict]:
    """What `state` must print on an untouched root: every described file under each of its names,
    and the symlink the manifest names, with the content read through it when the manifest has it."""
    out = {}
    for rec in records(manifest):
        out["/" + rec["path"]] = _file(rec)
        if rec.get("link_name"):
            out["/" + rec["link_name"]] = _file(rec)
    if manifest.get("symlink"):
        link = {"kind": "symlink", "target": manifest["symlink"]["target"]}
        if led_to := symlink_leads_to(manifest):
            link["resolves_to"] = led_to["sha256"]
        out["/" + manifest["symlink"]["path"]] = link
    return out


def same_inode(manifest: dict) -> list[tuple[str, str]]:
    return [("/" + r["path"], "/" + r["link_name"]) for r in records(manifest) if r.get("link_name")]


@dataclass
class Mutation:
    args: list[str]  # the probe's: TAG NEW UNLINK RENAME OVERWRITE LINK CHMOD
    before: dict[str, dict]  # every touched path as it was
    after: dict[str, dict]  # and as it must be; the overwritten file's digest is filled in by `mutate`
    used: set[str]
    overwritten: str
    pair: tuple[str, str]  # the two names the hardlink step leaves on one inode


def mutation(manifest: dict, tag: str, skip: set[str]) -> Mutation:
    """Five described files to change, and the state of every touched path before and after.

    Expected values come from the manifest, not from the guest, except the digest of the partly
    overwritten file. A field the change makes unpredictable (the time of a write) is left out.
    """
    led_to = symlink_leads_to(manifest)
    kept = skip | ({led_to["path"]} if led_to else set())
    plain = [
        r for r in records(manifest)
        if r["nlink"] == 1 and r["size"] >= 64 and r["mode"] & 0o7200 == 0o200
        and not r["path"].startswith(KEPT_AS_THEY_ARE) and r["path"] not in kept
    ]
    if len(plain) < 5:
        raise RuntimeError("the manifest describes too few plain files to change")
    rng = random.Random(f"{manifest['seed']}/{manifest['name']}/mutate/{tag[:1]}")
    unlink, rename, overwrite, link, chmod = picks = rng.sample(sorted(plain, key=lambda r: r["path"]), 5)
    paths = ["/" + r["path"] for r in picks]
    new_path = paths[0].rpartition("/")[0] + f"/new.{tag}"
    new = f"new {tag}\n".encode()
    overwritten = _file(overwrite)
    del overwritten["sha256"], overwritten["mtime"]
    after = {
        paths[0]: {"kind": "missing"},
        paths[1]: {"kind": "missing"},
        paths[1] + ".renamed": _file(rename),
        paths[2]: overwritten,
        paths[3]: _file(link) | {"nlink": 2},
        paths[3] + ".link": _file(link) | {"nlink": 2},
        paths[4]: _file(chmod) | {"mode": 0o640, "mtime": MUTATED_MTIME},
        new_path: {"kind": "file", "sha256": hashlib.sha256(new).hexdigest(), "size": len(new), "nlink": 1},
    }
    before = {path: {"kind": "missing"} for path in after} | {"/" + r["path"]: _file(r) for r in picks}
    return Mutation([tag, new_path, *paths], before, after, {r["path"] for r in picks}, paths[2],
                    (paths[3], paths[3] + ".link"))


def mutate(sandbox, change: Mutation) -> None:
    """Make the changes. The guest checks the bytes on both sides of the overwrite and reports the
    file's new digest, which every later check of that file expects."""
    answer = dict(part.split("=", 1) for part in probe(sandbox, "mutate", *change.args).split())
    digest = answer.get("overwritten", "")
    if answer.get("mutate") != "ok" or len(digest) != 64 or digest == change.before[change.overwritten]["sha256"]:
        raise RuntimeError(f"probe mutate answered {answer!r}")
    change.after[change.overwritten]["sha256"] = digest


def differences(expected: dict[str, dict], actual: dict[str, dict]) -> list[str]:
    out = []
    for path, want in expected.items():
        got = actual.get(path)
        if got is None:
            out.append(f"{path}: not reported")
            continue
        wrong = {k: (v, got.get(k)) for k, v in want.items() if got.get(k) != v}
        if wrong:
            out.append(f"{path}: " + ", ".join(f"{k} expected {w!r} got {g!r}" for k, (w, g) in sorted(wrong.items())))
    return out


def check(rows: Rows, name: str, sandbox, expected: dict[str, dict], pairs=(), **values) -> None:
    """Ask the guest for the state of every expected path and record whether it matches. `pairs`
    are two names that must be one inode."""
    actual = parse_state(probe(sandbox, "state", *expected))
    diffs = differences(expected, actual)
    for a, b in pairs:
        if actual.get(a, {}).get("inode") != actual.get(b, {}).get("inode") or "inode" not in actual.get(a, {}):
            diffs.append(f"{a} and {b}: not one inode")
    rows.emit("check", check=name, ok=not diffs, paths=len(expected), mismatches=len(diffs), first=diffs[:5], **values)


def injected_files(sandbox) -> dict[str, dict]:
    """The files a runtime may place itself, without their inode numbers: a clone has its own."""
    state = parse_state(probe(sandbox, "state", *INJECTED))
    return {path: {k: v for k, v in rec.items() if k != "inode"} for path, rec in state.items()}


def write_check(rows: Rows, sandbox, who: str) -> None:
    mounts = probe(sandbox, "mounts")
    root = next((line for line in reversed(mounts.splitlines()) if line.split(" ")[1:2] == ["/"]), "")
    try:
        answer, ok = probe(sandbox, "write-check", "/").strip(), True
    except RuntimeError as exc:
        answer, ok = str(exc), False
    rows.emit("check", check="root_is_writable", who=who, ok=ok, answer=answer, root_mount=root, mount_table=mounts.splitlines())


def lifecycle(opts: dict, manifest: dict, rows: Rows) -> None:
    from rvisor import Client, Image, Sandbox

    for row, cls, attr, why in SDK_GAPS:
        if hasattr({"Sandbox": Sandbox, "Image": Image}[cls], attr):
            # The call has appeared: the row may no longer claim it is absent, and nothing here uses it yet.
            rows.emit("check", check=row, ok=False, answer=f"{cls}.{attr} exists and this workload does not exercise it")
        else:
            rows.emit("unavailable", what=row, reason=why)
    rows.emit("unavailable", what="restore_on_fresh_worker", reason="the SDK cannot name the worker a restore is placed on")
    rows.emit("unavailable", what="xattr_check", reason="the guest's busybox has no getfattr")
    if not manifest.get("symlink"):
        rows.emit("unavailable", what="symlink_check", reason="the corpus manifest names no symlink")
    elif not symlink_leads_to(manifest):
        rows.emit("unavailable", what="symlink_content_check", reason="the symlink leads to no file the corpus manifest describes")
    if not same_inode(manifest):
        rows.emit("unavailable", what="hard_link_check", reason="the corpus manifest names no second name of a file")

    client = Client(os.environ["RVISOR_API_URL"])
    sandboxes: dict[str, object] = {}
    snapshots = []
    untouched = expected_from_manifest(manifest)
    # The command is in the cold-boot spec the import wrote; the SDK refuses one beside a spec digest.
    create = dict(client=client, wait_ready=True, runtime=opts["runtime"], spec_digest=opts["spec_digest"],
                  image_digest=opts["image_digest"], cpu_millis=opts["cpu_millis"], memory_mib=opts["memory_mib"])
    try:
        with rows.phase("create_to_first_exec"):
            with rows.phase("create"):
                sandboxes["parent"] = parent = Sandbox.create(**create)
            if probe(parent, "ping").strip() != "pong":
                raise RuntimeError("guest probe did not answer")
        rows.emit("object", role="parent", id=parent.id)
        fixed = {"/" + manifest[k]["path"]: _file(manifest[k]) for k in ("first", "middle", "last")}
        with rows.phase("first_corpus_bytes"):
            check(rows, "first_middle_last", parent, fixed, who="parent")
        with rows.phase("sample"):
            check(rows, "sample_matches_manifest", parent, untouched, same_inode(manifest), who="parent")
        write_check(rows, parent, "parent")

        first = mutation(manifest, "p" + uuid.uuid4().hex[:8], set())
        with rows.phase("mutate"):
            mutate(parent, first)
        changed = first.after
        check(rows, "parent_has_its_changes", parent, changed, [first.pair], who="parent")
        tree, one_inode = untouched | changed, [*same_inode(manifest), first.pair]
        injected = {"parent": injected_files(parent)}

        with rows.phase("snapshot_fork"):
            fork = parent.snapshot(mode="fork")
        snapshots.append(fork)
        rows.emit("object", role="snapshot_fork", id=fork.manifest_digest)
        for who in ("clone_a", "clone_b"):
            with rows.phase("restore_to_first_exec", who=who):
                with rows.phase("restore", who=who):
                    sandboxes[who] = clone = Sandbox.clone(fork, client=client, wait_ready=True)
                probe(clone, "ping")
            rows.emit("object", role=who, id=clone.id)
            check(rows, "clone_has_parent_tree", clone, tree, one_inode, who=who)
            write_check(rows, clone, who)
            injected[who] = injected_files(clone)
        rows.emit("injected", files=injected, same_everywhere=all(v == injected["parent"] for v in injected.values()))

        second = mutation(manifest, "a" + uuid.uuid4().hex[:8], first.used)
        mutate(sandboxes["clone_a"], second)
        check(rows, "clone_a_has_its_changes", sandboxes["clone_a"], second.after, [second.pair], who="clone_a")
        for who in ("parent", "clone_b"):
            check(rows, "unchanged_by_sibling_writes", sandboxes[who], tree | second.before, one_inode, who=who)

        with rows.phase("snapshot_stop"):
            stop = parent.snapshot(mode="stop")
        snapshots.append(stop)
        rows.emit("object", role="snapshot_stop", id=stop.manifest_digest)
        with rows.phase("restore_to_first_exec", who="from_stop"):
            with rows.phase("restore", who="from_stop"):
                sandboxes["from_stop"] = restored = Sandbox.clone(stop, client=client, wait_ready=True)
            probe(restored, "ping")
        rows.emit("object", role="from_stop", id=restored.id)
        check(rows, "stop_restore_has_parent_tree", restored, tree | second.before, one_inode, who="from_stop")
        write_check(rows, restored, "from_stop")
    finally:
        errors = []
        for who, sandbox in sandboxes.items():
            try:
                sandbox.terminate(grace_ms=0)
                sandbox.wait(timeout=30, poll_interval=0.05)
            except Exception as exc:  # noqa: BLE001 - every sandbox gets its turn
                errors.append(f"terminate {who}: {exc}")
        for snapshot in snapshots:
            try:
                client.delete_snapshot(snapshot.manifest_digest)
            except Exception as exc:  # noqa: BLE001
                errors.append(f"delete snapshot {snapshot.manifest_digest}: {exc}")
        client.close()
        rows.emit("cleanup", ok=not errors, errors=errors)


def main(argv=None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--manifest", required=True, help="the corpus manifest (`rvisor-root-disk-corpus/1`)")
    parser.add_argument("--spec-digest", required=True, help="cold-boot spec of the imported image (rvisor-image spec)")
    parser.add_argument("--image-digest", required=True)
    parser.add_argument("--runtime", default="rvisor")
    parser.add_argument("--layout", required=True, help="label of the root-disk layout under test, printed on every row")
    parser.add_argument("--repeats", type=int, default=3)
    parser.add_argument("--cpu-millis", type=int, default=1000)
    parser.add_argument("--memory-mib", type=int, default=512)
    parser.add_argument("--out", required=True, help="JSONL file to write (must not exist)")
    args = parser.parse_args(argv)
    manifest = json.loads(Path(args.manifest).read_text(encoding="utf-8"))
    if manifest.get("format") != MANIFEST_FORMAT:
        parser.error(f"{args.manifest}: format is {manifest.get('format')!r}, this workload reads {MANIFEST_FORMAT!r}")
    failed = 0
    with open(args.out, "x", encoding="utf-8") as out:
        common = {"corpus": manifest["name"], "runtime": args.runtime, "layout": args.layout}
        Rows(out, common).emit(
            "env", python=platform.python_version(), client=f"{platform.system()} {platform.machine()}",
            manifest={k: v for k, v in manifest.items() if k not in ("sample", "first", "middle", "last")}, spec_digest=args.spec_digest,
            image_digest=args.image_digest, cpu_millis=args.cpu_millis, memory_mib=args.memory_mib, repeats=args.repeats,
        )
        for repeat in range(1, args.repeats + 1):
            rows = Rows(out, common | {"repeat": repeat})
            try:
                lifecycle(vars(args), manifest, rows)
            except Exception as exc:  # noqa: BLE001 - the row is the report
                rows.emit("error", ok=False, error=f"{type(exc).__name__}: {exc}")
            rows.emit("complete", ok=rows.failed == 0, failed_rows=rows.failed)
            failed += rows.failed
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
