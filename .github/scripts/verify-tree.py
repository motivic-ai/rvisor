#!/usr/bin/env python3
"""Compares the bytes of every tracked regular file with the blob the index names.

A restored runner once read source files as zeros minutes after the checkout had written them
(#2472). Exits 0 only when every file was read and matches; prints one DIFFER line for each that
does not, as it finds them. With --drop, a difference is followed by a request to drop the clean
page cache and a second read of every file, with a SECOND line for each file that differed in
either read: one that matches the second time recovered, one that reads the same wrong bytes
twice persisted, and one with no DIFFER line matched the index the first time. The pair does not
name the layer at fault: the drop evicts clean pages the kernel chooses to evict, does not write
dirty ones out, and does not reach caches below it.

    verify-tree.py [--drop]

The bytes are compared as they are on disk: this repository has no attribute that converts
content at checkout. Only stage-0 entries for regular files are compared, so symbolic links,
submodule entries and conflicted paths are not. Names are printed as Python string literals.
VERIFY_TREE_DROP replaces the drop command (the tests use it).
"""

import errno
import hashlib
import os
import stat
import subprocess
import sys

DROP = "sudo -n sh -c 'echo 3 > /proc/sys/vm/drop_caches'"


def tracked():
    out = subprocess.run(["git", "ls-files", "-s", "-z", "--", ":/"], check=True, capture_output=True).stdout
    for entry in out.split(b"\0")[:-1]:
        meta, path = entry.split(b"\t", 1)
        mode, blob, stage = meta.split()
        if mode not in (b"120000", b"160000") and stage == b"0":
            yield path, blob.decode()


def read(path, blob):
    """What is at `path`, as text that starts with the blob hash of the bytes when they were read."""
    try:
        fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
        try:
            kind = os.fstat(fd).st_mode
            if not stat.S_ISREG(kind):
                return f"not a regular file ({stat.filemode(kind)})"
            with open(fd, "rb", closefd=False) as f:
                data = f.read()
        finally:
            os.close(fd)
    except OSError as e:
        return "a symbolic link" if e.errno == errno.ELOOP else e.strerror or type(e).__name__
    algo = hashlib.sha1 if len(blob) == 40 else hashlib.sha256
    digest = algo(b"blob %d\0" % len(data) + data).hexdigest()
    return f"{digest}, {len(data)} bytes, {len(data) - data.count(0)} of them not NUL"


def scan(want, label, also=()):
    differ = set()
    for path, blob in want:
        found = read(path, blob)
        if found.split(",")[0] != blob:
            differ.add(path)
        if path in differ or path in also:
            print(f"{label} {ascii(os.fsdecode(path))}: index {blob}; read {found}", flush=True)
    return differ


def main():
    want = list(tracked())
    if not want:
        print("no tracked files to compare")
        return 1
    differ = scan(want, "DIFFER")
    print(f"{len(differ)} of {len(want)} tracked files differ from the index", flush=True)
    if not differ:
        return 0
    if "--drop" in sys.argv[1:]:
        status = subprocess.run(os.environ.get("VERIFY_TREE_DROP", DROP), shell=True).returncode
        if status == 0:
            print("page-cache drop: requested; the second read follows", flush=True)
        else:
            print(f"page-cache drop: FAILED with status {status}; the second read may be from memory", flush=True)
        again = scan(want, "SECOND", differ)
        print(f"{len(again)} of {len(want)} tracked files differ from the index in the second read")
    return 1


if __name__ == "__main__":
    sys.exit(main())
