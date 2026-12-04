#!/usr/bin/env python3
"""Write a root filesystem tarball for Function replicas: a base tarball plus this host's
CPython and the rvisor Python SDK under `/app`.

    python3 e2e/python_image.py target/fixtures/x86_64-linux-gnu/ubuntu-base.tar.gz OUT.tar.gz

Give OUT to `rvisor local up --ubuntu-tarball`; the image is then the alias `ubuntu`, and a
replica runs with `PYTHONPATH=/app`. The interpreter, its standard library and the shared
libraries they load are copied from this host, so the host must be the base's distribution
(Ubuntu 24.04 for the pinned fixture). A stopgap until an image build can run.
"""

from __future__ import annotations

import io
import os
from pathlib import Path
import subprocess
import sys
import sysconfig
import tarfile

SKIP = {"test", "tests", "__pycache__", "idlelib", "tkinter", "ensurepip", "turtledemo", "lib2to3", "site-packages", "dist-packages"}
SDK = Path(__file__).resolve().parents[1] / "python" / "src" / "rvisor"


def shared_libraries(binary: Path) -> set[Path]:
    out = subprocess.run(["ldd", str(binary)], capture_output=True, text=True, check=False).stdout
    return {Path(part) for line in out.splitlines() for part in line.split() if part.startswith("/")}


def main(argv: list[str]) -> int:
    if len(argv) != 3:
        print(__doc__, file=sys.stderr)
        return 2
    base, out = Path(argv[1]), Path(argv[2])
    python = Path(sys.executable).resolve()
    stdlib = Path(sysconfig.get_path("stdlib"))
    files: dict[str, Path] = {str(python).lstrip("/"): python, "usr/bin/python3": python}
    for root, dirs, names in os.walk(stdlib):
        dirs[:] = [d for d in dirs if d not in SKIP]
        for name in names:
            files[str(Path(root, name)).lstrip("/")] = Path(root, name)
    for binary in [python, *stdlib.glob("lib-dynload/*.so")]:
        for lib in shared_libraries(binary):
            # Under the directory's real path: the base's `/lib` is a link to `usr/lib`.
            files[str(lib.parent.resolve() / lib.name).lstrip("/")] = lib.resolve()
    for root, dirs, names in os.walk(SDK):
        dirs[:] = [d for d in dirs if d != "__pycache__"]
        for name in names:
            files[str(Path("app/rvisor") / Path(root, name).relative_to(SDK))] = Path(root, name)

    with tarfile.open(base) as src, tarfile.open(out, "w:gz", format=tarfile.GNU_FORMAT) as dst:
        present = set()
        for member in src:
            present.add(member.name.removeprefix("./"))
            dst.addfile(member, src.extractfile(member) if member.isfile() else None)
        added = 0
        for name, path in sorted(files.items()):
            if name in present:
                continue
            data = path.read_bytes()
            info = tarfile.TarInfo(name)
            info.size, info.mode = len(data), 0o755 if os.access(path, os.X_OK) else 0o644
            dst.addfile(info, io.BytesIO(data))
            added += 1
    print(f"{out}: {base.name} plus {added} files ({python}, {stdlib}, the SDK under /app)")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
