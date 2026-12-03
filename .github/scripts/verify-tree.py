#!/usr/bin/env python3
"""Compares the bytes of every tracked regular file with the blob the index names.

A restored runner once read source files as zeros minutes after the checkout had written them
(#2472). Exits 0 only when every file was read and matches; prints one DIFFER line for each that
does not. With --drop, a difference is followed by a drop of the clean page cache and a second
read of every file, so each DIFFER line carries both reads: a file that matches after the drop
was wrong in memory only, one that reads the same wrong bytes twice is likely wrong on the disk.
Dirty pages are not dropped, and a failed drop is said.

    verify-tree.py [--drop]

The bytes are compared as they are on disk: this repository has no attribute that converts
content at checkout. Symbolic links and submodule entries are not compared.
VERIFY_TREE_DROP replaces the drop command (the tests use it).
"""

import hashlib
import os
import stat
import subprocess
import sys

DROP = "sudo sh -c 'echo 3 > /proc/sys/vm/drop_caches'"


def tracked():
    out = subprocess.run(["git", "ls-files", "-s", "-z"], check=True, capture_output=True).stdout
    for entry in out.split(b"\0")[:-1]:
        meta, path = entry.split(b"\t", 1)
        mode, blob, stage = meta.split()
        if mode not in (b"120000", b"160000") and stage == b"0":
            yield path, blob.decode()


def read(path, blob):
    """What is at `path`, as (hash or reason, description)."""
    try:
        kind = os.lstat(path).st_mode
        if not stat.S_ISREG(kind):
            return f"not a regular file ({stat.filemode(kind)})", ""
        with open(path, "rb") as f:
            data = f.read()
    except OSError as e:
        return e.strerror or type(e).__name__, ""
    algo = hashlib.sha1 if len(blob) == 40 else hashlib.sha256
    digest = algo(b"blob %d\0" % len(data) + data).hexdigest()
    return digest, f", {len(data)} bytes, {len(data) - data.count(0)} of them not NUL"


def main():
    top = subprocess.run(["git", "rev-parse", "--show-toplevel"], check=True, capture_output=True)
    os.chdir(top.stdout.rstrip(b"\n"))
    want = list(tracked())
    if not want:
        print("no tracked files to compare")
        return 1
    first = {path: read(path, blob) for path, blob in want}
    differ = [path for path, blob in want if first[path][0] != blob]
    print(f"{len(differ)} of {len(want)} tracked files differ from the index", flush=True)
    if not differ:
        return 0
    second = {}
    if "--drop" in sys.argv[1:]:
        status = subprocess.run(os.environ.get("VERIFY_TREE_DROP", DROP), shell=True).returncode
        if status == 0:
            print("page-cache drop: done; the second read is below")
        else:
            print(f"page-cache drop: FAILED with status {status}; the second read may be from memory")
        second = {path: read(path, blob) for path, blob in want}
    again = [path for path, blob in want if second and second[path][0] != blob]
    named = set(differ) | set(again)
    for path, blob in want:
        if path in named:
            line = f"DIFFER {path.decode(errors='backslashreplace')}: index {blob}; read {''.join(first[path])}"
            if second:
                line += f"; after the drop {''.join(second[path])}"
            print(line)
    if second:
        print(f"{len(again)} of {len(want)} tracked files differ from the index after the drop")
    return 1


if __name__ == "__main__":
    sys.exit(main())
