"""Wrap a corpus tar and the guest probe's tools as an OCI image layout of two layers.

The corpus (the `root-disk-corpus` example of `rvisor-image`) holds nothing a guest can run. Its
tar becomes the first layer byte for byte, so that layer's digest is the manifest's `tar_sha256`;
the second layer holds a static busybox and the directories a guest expects.
"""

from __future__ import annotations

import argparse
import hashlib
import io
import json
import os
from pathlib import Path
import platform
import shutil
import sys
import tarfile

MTIME = 1_700_000_000
ARGV = ["/bin/busybox", "sleep", "86400"]
ARCH = {"x86_64": "amd64", "aarch64": "arm64", "arm64": "arm64"}
TOOL_DIRS = (("bin", 0o755), ("dev", 0o755), ("proc", 0o755), ("sys", 0o755), ("root", 0o700), ("tmp", 0o1777))


def tools_layer(busybox: bytes) -> bytes:
    raw = io.BytesIO()
    with tarfile.open(fileobj=raw, mode="w", format=tarfile.GNU_FORMAT) as tar:
        for name, mode in TOOL_DIRS:
            info = tarfile.TarInfo(name)
            info.type, info.mode, info.mtime = tarfile.DIRTYPE, mode, MTIME
            tar.addfile(info)
        info = tarfile.TarInfo("bin/busybox")
        info.mode, info.mtime, info.size = 0o755, MTIME, len(busybox)
        tar.addfile(info, io.BytesIO(busybox))
    return raw.getvalue()


def _file_digest(path: Path) -> tuple[str, int]:
    sha, size = hashlib.sha256(), 0
    with open(path, "rb") as fh:
        while chunk := fh.read(1 << 20):
            sha.update(chunk)
            size += len(chunk)
    return sha.hexdigest(), size


def write_layout(corpus_tar: Path, manifest: dict, busybox: bytes, out: Path, machine: str) -> dict[str, int]:
    """Write the layout to the new directory `out`; return the ingest budgets it needs."""
    digest, size = _file_digest(corpus_tar)
    if (digest, size) != (manifest["tar_sha256"], manifest["tar_bytes"]):
        raise ValueError(f"{corpus_tar} is not the tar its manifest describes (sha256 {digest}, {size} bytes)")
    blobs = out / "blobs" / "sha256"
    blobs.mkdir(parents=True)
    try:
        os.link(corpus_tar, blobs / digest)
    except OSError:
        shutil.copyfile(corpus_tar, blobs / digest)

    def blob(data: bytes, media_type: str) -> dict:
        name = hashlib.sha256(data).hexdigest()
        (blobs / name).write_bytes(data)
        return {"mediaType": media_type, "digest": f"sha256:{name}", "size": len(data)}

    layer_type = "application/vnd.oci.image.layer.v1.tar"
    layers = [{"mediaType": layer_type, "digest": f"sha256:{digest}", "size": size}, blob(tools_layer(busybox), layer_type)]
    target = {"architecture": ARCH[machine], "os": "linux"}
    config = blob(
        json.dumps({**target, "config": {"Cmd": ARGV}, "rootfs": {"type": "layers", "diff_ids": [l["digest"] for l in layers]}}).encode(),
        "application/vnd.oci.image.config.v1+json",
    )
    image = blob(
        json.dumps({"schemaVersion": 2, "mediaType": "application/vnd.oci.image.manifest.v1+json", "config": config, "layers": layers}).encode(),
        "application/vnd.oci.image.manifest.v1+json",
    )
    (out / "index.json").write_text(json.dumps({"schemaVersion": 2, "manifests": [image | {"platform": target}]}), encoding="utf-8")
    (out / "oci-layout").write_text(json.dumps({"imageLayoutVersion": "1.0.0"}), encoding="utf-8")
    entries = sum(manifest[k] for k in ("regular_files", "directories", "symlinks", "hard_link_names")) + len(TOOL_DIRS) + 1
    total = size + layers[1]["size"]
    return {
        "max-layer-entries": entries,
        "max-total-inodes": entries,
        "max-layer-uncompressed-bytes": total,
        "max-total-uncompressed-bytes": total,
    }


def main(argv=None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("corpus_tar")
    parser.add_argument("manifest")
    parser.add_argument("--busybox", required=True, help="a static busybox for the guest's architecture")
    parser.add_argument("--out", required=True, help="the layout directory to write (must not exist)")
    parser.add_argument("--machine", default=platform.machine(), choices=sorted(ARCH))
    args = parser.parse_args(argv)
    manifest = json.loads(Path(args.manifest).read_text(encoding="utf-8"))
    budgets = write_layout(Path(args.corpus_tar), manifest, Path(args.busybox).read_bytes(), Path(args.out), args.machine)
    # The flags `rvisor-image import --format oci` needs for a tree of this size.
    print(" ".join(f"--{flag} {value}" for flag, value in budgets.items()))
    return 0


if __name__ == "__main__":
    sys.exit(main())
