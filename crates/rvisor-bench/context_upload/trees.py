#!/usr/bin/env python3
"""Deterministic synthetic build-context trees, blob digests, mutations, and verification."""

from __future__ import annotations

import argparse
from dataclasses import dataclass
import hashlib
import json
import math
import os
from pathlib import Path
import stat
import struct
from typing import Any, Iterator, Mapping

from wire import PhaseTimer

BLOB_DOMAIN_PREFIX = b"rvisor-blob-v1\x00"
BLOB_CLASS_DATA = 0x00
LEAF_SIZE = 65536
BASE_MTIME = 1_700_000_000
DIR_MODE = 0o755
FILE_MODE = 0o644
EXEC_FILE_MODE = 0o755

_MIB = 1024 * 1024

# Fixed ASCII source-like lines used to generate realistic compressible text files.
_TEXT_LINES: tuple[bytes, ...] = (
    b"use std::collections::{BTreeMap, HashMap};\n",
    b"use std::io::{self, Read, Write};\n",
    b"use std::path::{Path, PathBuf};\n",
    b"use std::sync::atomic::{AtomicU64, Ordering};\n",
    b"\n",
    b"/// Deterministic build context entry metadata.\n",
    b"#[derive(Clone, Debug, Eq, PartialEq)]\n",
    b"pub struct ContextRecord {\n",
    b"    pub path: String,\n",
    b"    pub mode: u32,\n",
    b"    pub mtime: i64,\n",
    b"    pub size: u64,\n",
    b"}\n",
    b"impl ContextRecord {\n",
    b"    pub fn is_executable(&self) -> bool {\n",
    b"        (self.mode & 0o111) != 0\n",
    b"    }\n",
    b"    pub fn normalized_mode(&self) -> u32 {\n",
    b"        self.mode & 0o7777\n",
    b"    }\n",
    b"}\n",
    b"fn validate_relative_path(path: &str) -> Result<(), &'static str> {\n",
    b"    if path.is_empty() || path.starts_with('/') {\n",
    b"        return Err(\"path must be relative and non-empty\");\n",
    b"    }\n",
    b"    for part in path.split('/') {\n",
    b"        if part.is_empty() || part == \".\" || part == \"..\" {\n",
    b"            return Err(\"path contains invalid component\");\n",
    b"        }\n",
    b"    }\n",
    b"    Ok(())\n",
    b"}\n",
    b"def build_manifest(root: str, entries: list[dict]) -> dict:\n",
    b"    entries.sort(key=lambda item: item['path'].encode('utf-8'))\n",
    b"    return {'version': 1, 'root': root, 'entries': entries}\n",
    b"def stream_chunks(handle, chunk_size: int = 65536):\n",
    b"    while True:\n",
    b"        block = handle.read(chunk_size)\n",
    b"        if not block:\n",
    b"            break\n",
    b"        yield block\n",
    b"# Configuration block for regional build worker cache settings.\n",
    b"[storage.cache]\n",
    b"max_entries = 200000\n",
    b"leaf_bytes = 65536\n",
    b"pack_small_files = true\n",
    b"verify_digests = true\n",
    b"{\"kind\": \"file\", \"mode\": 420, \"mtime\": 1700000000}\n",
    b"{\"status\": \"ok\", \"stored\": 0, \"bytes\": 0}\n",
    b"let mut total_bytes: u64 = 0;\n",
    b"for entry in entries.iter() {\n",
    b"    total_bytes = total_bytes.saturating_add(entry.size);\n",
    b"}\n",
    b"assert!(total_bytes <= 2 * 1024 * 1024 * 1024);\n",
    b"return Ok(total_bytes);\n",
    b"// Keep hot paths allocation-free and streaming end-to-end.\n",
    b"fn hash_leaf(data: &[u8]) -> [u8; 32] {\n",
    b"    let mut hasher = Sha256::new();\n",
    b"    hasher.update(data);\n",
    b"    hasher.finalize().into()\n",
    b"}\n",
    b"const DEFAULT_TIMEOUT_SECS: u64 = 60;\n",
    b"const MAX_SINGLE_FILE_BYTES: u32 = 256 * 1024 * 1024;\n",
    b"// End of generated source module section.\n",
)
assert len(_TEXT_LINES) == 64


class LeafHasher:
    """Streaming rvisor-blob-v1 Sha256Leaf hasher."""

    def __init__(self, expected_size: int) -> None:
        if expected_size < 0:
            raise ValueError(f"negative expected size: {expected_size}")
        self._expected_size = expected_size
        self._seen = 0
        self._buf = bytearray()
        self._root = hashlib.sha256(
            BLOB_DOMAIN_PREFIX
            + bytes([BLOB_CLASS_DATA])
            + struct.pack("<IQ", LEAF_SIZE, expected_size)
        )

    def update(self, data: bytes | bytearray | memoryview) -> None:
        n = len(data)
        if n == 0:
            return
        self._seen += n
        if self._seen > self._expected_size:
            raise ValueError(
                f"data exceeded expected length {self._expected_size} (got {self._seen})"
            )
        if not self._buf and n == LEAF_SIZE:
            self._root.update(hashlib.sha256(data).digest())
            return
        view = memoryview(data)
        off = 0
        if self._buf:
            need = LEAF_SIZE - len(self._buf)
            take = min(need, n)
            self._buf.extend(view[:take])
            off += take
            if len(self._buf) == LEAF_SIZE:
                self._root.update(hashlib.sha256(self._buf).digest())
                self._buf.clear()
        while n - off >= LEAF_SIZE:
            self._root.update(hashlib.sha256(view[off : off + LEAF_SIZE]).digest())
            off += LEAF_SIZE
        if off < n:
            self._buf.extend(view[off:])

    def hexdigest(self) -> str:
        if self._seen != self._expected_size:
            raise ValueError(
                f"data length mismatch: expected {self._expected_size}, hashed {self._seen}"
            )
        if self._buf:
            self._root.update(hashlib.sha256(self._buf).digest())
            self._buf.clear()
        return self._root.hexdigest()


def blob_digest_bytes(data: bytes) -> str:
    h = LeafHasher(len(data))
    h.update(data)
    return h.hexdigest()


def blob_digest_file(
    path: str | Path,
    expected_size: int | None = None,
    timer: PhaseTimer | None = None,
) -> tuple[str, int]:
    """Stream-hash a regular file into its rvisor-blob-v1 digest."""
    if expected_size is None:
        expected_size = os.lstat(path).st_size
    hasher = LeafHasher(expected_size)
    total = 0
    if timer is not None:
        with timer.use("read"):
            fh = open(path, "rb")
        try:
            while True:
                with timer.use("read"):
                    chunk = fh.read(LEAF_SIZE)
                if not chunk:
                    break
                total += len(chunk)
                if total > expected_size:
                    raise RuntimeError(
                        f"file grew while reading {path}: expected {expected_size}, read {total}"
                    )
                with timer.use("hash"):
                    hasher.update(chunk)
        finally:
            fh.close()
        if total != expected_size:
            raise RuntimeError(
                f"file shrunk while reading {path}: expected {expected_size}, read {total}"
            )
        with timer.use("hash"):
            digest = hasher.hexdigest()
    else:
        with open(path, "rb") as fh:
            while True:
                chunk = fh.read(LEAF_SIZE)
                if not chunk:
                    break
                total += len(chunk)
                if total > expected_size:
                    raise RuntimeError(
                        f"file grew while reading {path}: expected {expected_size}, read {total}"
                    )
                hasher.update(chunk)
        if total != expected_size:
            raise RuntimeError(
                f"file shrunk while reading {path}: expected {expected_size}, read {total}"
            )
        digest = hasher.hexdigest()
    return digest, total


def _hash_u64(seed: int, tag: bytes, index: int) -> int:
    h = hashlib.sha256(struct.pack("<QQ", seed & 0xFFFFFFFFFFFFFFFF, index) + tag).digest()
    return struct.unpack_from("<Q", h, 0)[0]


def _incompressible_chunks(seed: int, file_id: int, size: int) -> Iterator[bytes]:
    remaining = size
    counter = 0
    s = seed & 0xFFFFFFFFFFFFFFFF
    while remaining > 0:
        n = min(LEAF_SIZE, remaining)
        yield hashlib.shake_128(struct.pack("<QQQ", s, file_id, counter)).digest(n)
        remaining -= n
        counter += 1


def _text_chunks(seed: int, file_id: int, size: int) -> Iterator[bytes]:
    remaining = size
    s = seed & 0xFFFFFFFFFFFFFFFF
    header = f"// rvisor-context seed={s} id={file_id}\n".encode("ascii")
    buf = bytearray()
    if remaining <= len(header):
        yield header[:remaining]
        return
    buf.extend(header)
    remaining -= len(header)
    counter = 0
    while remaining > 0:
        selector = hashlib.shake_128(struct.pack("<QQQ", s, file_id, counter)).digest(256)
        counter += 1
        for b in selector:
            line = _TEXT_LINES[b & 63]
            if len(line) >= remaining:
                buf.extend(line[:remaining])
                remaining = 0
                break
            buf.extend(line)
            remaining -= len(line)
            if len(buf) >= LEAF_SIZE:
                yield bytes(buf[:LEAF_SIZE])
                del buf[:LEAF_SIZE]
    if buf:
        yield bytes(buf)


@dataclass(frozen=True)
class ManifestEntry:
    path: str
    kind: str  # "file" | "dir" | "symlink"
    mode: int
    mtime: int
    size: int | None = None
    digest: str | None = None
    target: str | None = None

    def to_dict(self) -> dict[str, Any]:
        out: dict[str, Any] = {
            "path": self.path,
            "kind": self.kind,
            "mode": self.mode,
            "mtime": self.mtime,
        }
        if self.kind == "file":
            out["size"] = self.size
            out["digest"] = self.digest
        elif self.kind == "symlink":
            out["target"] = self.target
        return out

    @classmethod
    def from_dict(cls, data: Mapping[str, Any]) -> ManifestEntry:
        kind = str(data["kind"])
        return cls(
            path=str(data["path"]),
            kind=kind,
            mode=int(data["mode"]),
            mtime=int(data["mtime"]),
            size=int(data["size"]) if kind == "file" else None,
            digest=str(data["digest"]) if kind == "file" else None,
            target=str(data["target"]) if kind == "symlink" else None,
        )


@dataclass(frozen=True)
class TreeManifest:
    tree: str
    seed: int
    scale: float
    entries: list[ManifestEntry]
    small_files: list[str]
    large_files: list[str]
    file_specs: dict[str, tuple[int, int, bool]]  # path -> (file_id, original_size, is_text)

    def to_dict(self) -> dict[str, Any]:
        return {
            "tree": self.tree,
            "seed": self.seed,
            "scale": self.scale,
            "entries": [e.to_dict() for e in self.entries],
            "small_files": list(self.small_files),
            "large_files": list(self.large_files),
            "file_specs": {
                k: [v[0], v[1], v[2]] for k, v in self.file_specs.items()
            },
        }

    @classmethod
    def from_dict(cls, data: Mapping[str, Any]) -> TreeManifest:
        return cls(
            tree=str(data["tree"]),
            seed=int(data["seed"]),
            scale=float(data["scale"]),
            entries=[ManifestEntry.from_dict(e) for e in data["entries"]],
            small_files=[str(p) for p in data.get("small_files", [])],
            large_files=[str(p) for p in data.get("large_files", [])],
            file_specs={
                str(k): (int(v[0]), int(v[1]), bool(v[2]))
                for k, v in data.get("file_specs", {}).items()
            },
        )


def manifest_fingerprint(entries: list[ManifestEntry] | list[dict[str, Any]]) -> tuple[str, str]:
    """Return (tree_digest, file_digests_sha256) over sorted entries from manifest or listing."""
    tree_h = hashlib.sha256()
    files_h = hashlib.sha256()
    for item in entries:
        if isinstance(item, ManifestEntry):
            d = item.to_dict()
        else:
            d = item
        line = json.dumps(d, sort_keys=True, separators=(",", ":")).encode("utf-8")
        tree_h.update(line)
        tree_h.update(b"\n")
        if d.get("kind") == "file":
            files_h.update(f"{d['path']}\0{d['digest']}\n".encode("utf-8"))
    return tree_h.hexdigest(), files_h.hexdigest()


def save_manifest(manifest: TreeManifest, path: str | Path) -> None:
    p = Path(path)
    p.parent.mkdir(parents=True, exist_ok=True)
    p.write_text(json.dumps(manifest.to_dict(), separators=(",", ":")), encoding="utf-8")


def load_manifest(path: str | Path) -> TreeManifest:
    return TreeManifest.from_dict(json.loads(Path(path).read_text(encoding="utf-8")))


def _write_streamed_file(
    full_path: Path,
    chunks: Iterator[bytes],
    size: int,
    mode: int,
    mtime: int,
) -> str:
    hasher = LeafHasher(size)
    with open(full_path, "wb") as fh:
        for chunk in chunks:
            fh.write(chunk)
            hasher.update(chunk)
    os.chmod(full_path, mode)
    os.utime(full_path, (mtime, mtime))
    return hasher.hexdigest()


def _small_file_size(seed: int, index: int) -> int:
    u = _hash_u64(seed, b"small-size", index)
    if (u % 3) == 0:
        return 4096 + int((u >> 8) % 4097)
    return 1024 + int((u >> 8) % 4096)


def _large_file_size(seed: int, index: int, size_mult: float) -> int:
    u = _hash_u64(seed, b"large-size", index)
    if (u % 5) < 3:
        raw = 4 * _MIB + int((u >> 8) % (20 * _MIB + 1))
    else:
        raw = 24 * _MIB + int((u >> 8) % (40 * _MIB + 1))
    if size_mult == 1.0:
        return raw
    return max(1024, int(round(raw * size_mult)))


def _make_dir_layout(n_dirs: int) -> tuple[list[str], list[str]]:
    """Return (all_dirs, leaf_dirs) with exactly n_dirs directories in a 2-level hierarchy."""
    if n_dirs <= 1:
        return ["d00"], ["d00"]
    top_count = max(1, min(n_dirs, int(round(math.sqrt(n_dirs)))))
    if top_count == n_dirs:
        dirs = [f"d{i:02d}" for i in range(n_dirs)]
        return dirs, dirs
    sub_total = n_dirs - top_count
    all_dirs: list[str] = []
    leaf_dirs: list[str] = []
    for t in range(top_count):
        top = f"d{t:02d}"
        all_dirs.append(top)
        sub_count = sub_total // top_count + (1 if t < (sub_total % top_count) else 0)
        if sub_count == 0:
            leaf_dirs.append(top)
        else:
            for s in range(sub_count):
                sub = f"{top}/s{s:02d}"
                all_dirs.append(sub)
                leaf_dirs.append(sub)
    return all_dirs, leaf_dirs


def generate_tree(
    tree_kind: str,
    out_dir: str | Path,
    *,
    seed: int = 1,
    scale: float = 1.0,
    manifest_path: str | Path | None = None,
) -> TreeManifest:
    """Generate the `small` or `mixed` synthetic context tree deterministically."""
    if tree_kind not in ("small", "mixed"):
        raise ValueError(f"unknown tree kind: {tree_kind!r} (expected 'small' or 'mixed')")
    if scale <= 0:
        raise ValueError(f"scale must be positive, got {scale}")

    root = Path(out_dir)
    root.mkdir(parents=True, exist_ok=True)

    entries: list[ManifestEntry] = []
    small_files: list[str] = []
    large_files: list[str] = []
    file_specs: dict[str, tuple[int, int, bool]] = {}
    all_dirs: list[str] = []

    if tree_kind == "small":
        n_files = max(1, int(round(20_000 * scale)))
        n_dirs = max(1, int(round(400 * scale)))
        all_dirs, leaf_dirs = _make_dir_layout(n_dirs)
        for rel_dir in all_dirs:
            dpath = root / rel_dir
            dpath.mkdir(parents=True, exist_ok=True)
            os.chmod(dpath, DIR_MODE)
            entries.append(
                ManifestEntry(path=rel_dir, kind="dir", mode=DIR_MODE, mtime=BASE_MTIME)
            )
        for i in range(n_files):
            parent = leaf_dirs[i % len(leaf_dirs)]
            rel_path = f"{parent}/f{i:05d}.txt"
            size = _small_file_size(seed, i)
            mode = EXEC_FILE_MODE if (i % 20 == 0) else FILE_MODE
            file_id = i + 1
            digest = _write_streamed_file(
                root / rel_path,
                _text_chunks(seed, file_id, size),
                size,
                mode,
                BASE_MTIME,
            )
            entries.append(
                ManifestEntry(
                    path=rel_path,
                    kind="file",
                    mode=mode,
                    mtime=BASE_MTIME,
                    size=size,
                    digest=digest,
                )
            )
            small_files.append(rel_path)
            file_specs[rel_path] = (file_id, size, True)
    else:
        n_small = max(1, int(round(2_000 * scale)))
        n_large = max(2, int(round(40 * scale)))
        size_mult = (40.0 * scale) / n_large
        n_src_dirs = max(1, int(round(39 * scale)))
        src_dirs = [f"src/pkg{j:02d}" for j in range(n_src_dirs)]
        all_dirs = ["blobs", "src", *src_dirs]
        for rel_dir in all_dirs:
            dpath = root / rel_dir
            dpath.mkdir(parents=True, exist_ok=True)
            os.chmod(dpath, DIR_MODE)
            entries.append(
                ManifestEntry(path=rel_dir, kind="dir", mode=DIR_MODE, mtime=BASE_MTIME)
            )
        for i in range(n_large):
            rel_path = f"blobs/blob{i:03d}.bin"
            size = _large_file_size(seed, i, size_mult)
            file_id = 10_000_000 + i
            digest = _write_streamed_file(
                root / rel_path,
                _incompressible_chunks(seed, file_id, size),
                size,
                FILE_MODE,
                BASE_MTIME,
            )
            entries.append(
                ManifestEntry(
                    path=rel_path,
                    kind="file",
                    mode=FILE_MODE,
                    mtime=BASE_MTIME,
                    size=size,
                    digest=digest,
                )
            )
            large_files.append(rel_path)
            file_specs[rel_path] = (file_id, size, False)
        for i in range(n_small):
            parent = src_dirs[i % len(src_dirs)]
            rel_path = f"{parent}/mod{i:04d}.rs"
            size = _small_file_size(seed ^ 0xA5A5, i)
            mode = EXEC_FILE_MODE if (i % 20 == 0) else FILE_MODE
            file_id = i + 1
            digest = _write_streamed_file(
                root / rel_path,
                _text_chunks(seed, file_id, size),
                size,
                mode,
                BASE_MTIME,
            )
            entries.append(
                ManifestEntry(
                    path=rel_path,
                    kind="file",
                    mode=mode,
                    mtime=BASE_MTIME,
                    size=size,
                    digest=digest,
                )
            )
            small_files.append(rel_path)
            file_specs[rel_path] = (file_id, size, True)

    # Set directory mtimes bottom-up after all children have been created.
    for rel_dir in sorted(all_dirs, key=lambda p: p.count("/"), reverse=True):
        os.utime(root / rel_dir, (BASE_MTIME, BASE_MTIME))

    entries.sort(key=lambda e: e.path.encode("utf-8"))
    small_files.sort(key=lambda p: p.encode("utf-8"))
    large_files.sort(key=lambda p: p.encode("utf-8"))
    manifest = TreeManifest(
        tree=tree_kind,
        seed=seed,
        scale=scale,
        entries=entries,
        small_files=small_files,
        large_files=large_files,
        file_specs=file_specs,
    )
    if manifest_path is not None:
        save_manifest(manifest, manifest_path)
    return manifest


def _replace_entry(
    manifest: TreeManifest,
    updated: ManifestEntry,
) -> TreeManifest:
    new_entries = [updated if e.path == updated.path else e for e in manifest.entries]
    return TreeManifest(
        tree=manifest.tree,
        seed=manifest.seed,
        scale=manifest.scale,
        entries=new_entries,
        small_files=list(manifest.small_files),
        large_files=list(manifest.large_files),
        file_specs=dict(manifest.file_specs),
    )


def _entry_by_path(manifest: TreeManifest, path: str) -> ManifestEntry:
    for e in manifest.entries:
        if e.path == path:
            return e
    raise KeyError(f"path not found in manifest: {path!r}")


def _set_mtime(path: Path, mtime: int) -> None:
    try:
        os.utime(path, (mtime, mtime), follow_symlinks=False)
    except NotImplementedError:
        if not path.is_symlink():
            os.utime(path, (mtime, mtime))


def mutate_small_file(
    tree_dir: str | Path,
    manifest: TreeManifest,
    seed: int,
) -> tuple[TreeManifest, dict[str, Any]]:
    """Rewrite one seed-selected small file in place."""
    if not manifest.small_files:
        raise ValueError("manifest has no small files to mutate")
    root = Path(tree_dir)
    idx = _hash_u64(seed, b"mutate-small", 0) % len(manifest.small_files)
    rel_path = manifest.small_files[idx]
    old = _entry_by_path(manifest, rel_path)
    assert old.size is not None and old.digest is not None
    new_size = _small_file_size(seed ^ 0x55AA, idx + 777)
    if new_size == old.size:
        new_size = old.size + 17 if old.size < 8175 else old.size - 17
    new_mtime = old.mtime + 10
    new_digest = _write_streamed_file(
        root / rel_path,
        _text_chunks(seed ^ 0x9999, 50_000_000 + idx, new_size),
        new_size,
        old.mode,
        new_mtime,
    )
    updated = ManifestEntry(
        path=rel_path,
        kind="file",
        mode=old.mode,
        mtime=new_mtime,
        size=new_size,
        digest=new_digest,
    )
    info = {
        "mutation": "small_edit",
        "path": rel_path,
        "old_size": old.size,
        "new_size": new_size,
        "old_digest": old.digest,
        "new_digest": new_digest,
        "old_mtime": old.mtime,
        "new_mtime": new_mtime,
    }
    return _replace_entry(manifest, updated), info


def mutate_large_middle(
    tree_dir: str | Path,
    manifest: TreeManifest,
    seed: int,
) -> tuple[TreeManifest, dict[str, Any]]:
    """Modify 16 bytes in the middle of one seed-selected large file without changing length."""
    if not manifest.large_files:
        raise ValueError("manifest has no large files to mutate")
    root = Path(tree_dir)
    idx = _hash_u64(seed, b"mutate-middle", 0) % len(manifest.large_files)
    rel_path = manifest.large_files[idx]
    old = _entry_by_path(manifest, rel_path)
    assert old.size is not None and old.digest is not None
    patch_len = min(16, old.size)
    offset = max(0, (old.size // 2) - (patch_len // 2))
    full_path = root / rel_path
    with open(full_path, "r+b") as fh:
        fh.seek(offset)
        before = fh.read(patch_len)
        after = bytes(b ^ 0xA5 for b in before)
        fh.seek(offset)
        fh.write(after)
    new_mtime = old.mtime + 10
    os.utime(full_path, (new_mtime, new_mtime))
    new_digest, checked_size = blob_digest_file(full_path, expected_size=old.size)
    assert checked_size == old.size
    updated = ManifestEntry(
        path=rel_path,
        kind="file",
        mode=old.mode,
        mtime=new_mtime,
        size=old.size,
        digest=new_digest,
    )
    info = {
        "mutation": "middle_edit",
        "path": rel_path,
        "offset": offset,
        "bytes_changed": patch_len,
        "old_size": old.size,
        "new_size": old.size,
        "old_digest": old.digest,
        "new_digest": new_digest,
        "old_mtime": old.mtime,
        "new_mtime": new_mtime,
    }
    return _replace_entry(manifest, updated), info


def mutate_large_front_grow(
    tree_dir: str | Path,
    manifest: TreeManifest,
    seed: int,
) -> tuple[TreeManifest, dict[str, Any]]:
    """Prepend 16 deterministic bytes to one seed-selected large file, growing its length."""
    if not manifest.large_files:
        raise ValueError("manifest has no large files to mutate")
    root = Path(tree_dir)
    mid_idx = _hash_u64(seed, b"mutate-middle", 0) % len(manifest.large_files)
    idx = _hash_u64(seed, b"mutate-front", 0) % len(manifest.large_files)
    if len(manifest.large_files) > 1 and idx == mid_idx:
        idx = (idx + 1) % len(manifest.large_files)
    rel_path = manifest.large_files[idx]
    old = _entry_by_path(manifest, rel_path)
    assert old.size is not None and old.digest is not None
    prefix = hashlib.sha256(struct.pack("<Q", seed & 0xFFFFFFFFFFFFFFFF) + b"front-grow").digest()[:16]
    new_size = old.size + len(prefix)
    full_path = root / rel_path
    parent_rel = rel_path.rsplit("/", 1)[0] if "/" in rel_path else ""
    parent_mtime = _entry_by_path(manifest, parent_rel).mtime if parent_rel else None

    tmp_path = full_path.parent / f".grow-{os.getpid()}-{idx}.tmp"
    hasher = LeafHasher(new_size)
    try:
        with open(full_path, "rb") as src, open(tmp_path, "wb") as dst:
            dst.write(prefix)
            hasher.update(prefix)
            while True:
                chunk = src.read(LEAF_SIZE)
                if not chunk:
                    break
                dst.write(chunk)
                hasher.update(chunk)
        os.chmod(tmp_path, old.mode)
        new_mtime = old.mtime + 10
        os.utime(tmp_path, (new_mtime, new_mtime))
        os.replace(tmp_path, full_path)
    except Exception:
        if tmp_path.exists():
            tmp_path.unlink()
        raise
    if parent_rel and parent_mtime is not None:
        os.utime(root / parent_rel, (parent_mtime, parent_mtime))

    new_digest = hasher.hexdigest()
    updated = ManifestEntry(
        path=rel_path,
        kind="file",
        mode=old.mode,
        mtime=new_mtime,
        size=new_size,
        digest=new_digest,
    )
    info = {
        "mutation": "front_grow",
        "path": rel_path,
        "prepended_bytes": len(prefix),
        "old_size": old.size,
        "new_size": new_size,
        "old_digest": old.digest,
        "new_digest": new_digest,
        "old_mtime": old.mtime,
        "new_mtime": new_mtime,
    }
    return _replace_entry(manifest, updated), info


def mutate_all_mtimes(
    tree_dir: str | Path,
    manifest: TreeManifest,
    seed: int,
    *,
    delta: int = 100,
) -> tuple[TreeManifest, dict[str, Any]]:
    """Shift every entry's mtime in the tree without changing any file content."""
    del seed  # deterministic shift across all entries
    root = Path(tree_dir)
    new_entries: list[ManifestEntry] = []
    dirs: list[tuple[str, int]] = []
    for entry in manifest.entries:
        new_mtime = entry.mtime + delta
        new_entries.append(
            ManifestEntry(
                path=entry.path,
                kind=entry.kind,
                mode=entry.mode,
                mtime=new_mtime,
                size=entry.size,
                digest=entry.digest,
                target=entry.target,
            )
        )
        if entry.kind == "dir":
            dirs.append((entry.path, new_mtime))
        else:
            _set_mtime(root / entry.path, new_mtime)
    for rel_dir, new_mtime in sorted(dirs, key=lambda item: item[0].count("/"), reverse=True):
        os.utime(root / rel_dir, (new_mtime, new_mtime))
    updated = TreeManifest(
        tree=manifest.tree,
        seed=manifest.seed,
        scale=manifest.scale,
        entries=new_entries,
        small_files=list(manifest.small_files),
        large_files=list(manifest.large_files),
        file_specs=dict(manifest.file_specs),
    )
    return updated, {
        "mutation": "mtimes",
        "delta_s": delta,
        "changed_entries": len(new_entries),
    }


def restore_tree_to_base(
    tree_dir: str | Path,
    base_manifest: TreeManifest,
    mutated_paths: set[str],
    mtimes_shifted: bool,
) -> None:
    """Restore only mutated files and shifted mtimes back to base_manifest."""
    root = Path(tree_dir)
    entry_map = {e.path: e for e in base_manifest.entries}
    for rel_path in sorted(mutated_paths):
        entry = entry_map[rel_path]
        file_id, orig_size, is_text = base_manifest.file_specs[rel_path]
        chunks = (
            _text_chunks(base_manifest.seed, file_id, orig_size)
            if is_text
            else _incompressible_chunks(base_manifest.seed, file_id, orig_size)
        )
        _write_streamed_file(root / rel_path, chunks, orig_size, entry.mode, entry.mtime)
    if mtimes_shifted or mutated_paths:
        dirs: list[ManifestEntry] = []
        for entry in base_manifest.entries:
            if entry.kind == "dir":
                dirs.append(entry)
            elif mtimes_shifted:
                _set_mtime(root / entry.path, entry.mtime)
        for entry in sorted(dirs, key=lambda e: e.path.count("/"), reverse=True):
            os.utime(root / entry.path, (entry.mtime, entry.mtime))


def scan_tree_manifest(tree_dir: str | Path) -> list[ManifestEntry]:
    """Walk tree_dir on disk and compute sorted ManifestEntry records with blob digests."""
    root = Path(tree_dir)
    entries: list[ManifestEntry] = []
    stack: list[tuple[Path, str]] = [(root, "")]
    while stack:
        cur_path, prefix = stack.pop()
        with os.scandir(cur_path) as it:
            for de in it:
                rel = f"{prefix}/{de.name}" if prefix else de.name
                st = os.lstat(de.path)
                mode = stat.S_IMODE(st.st_mode)
                mtime = st.st_mtime_ns // 1_000_000_000
                if stat.S_ISDIR(st.st_mode):
                    entries.append(
                        ManifestEntry(path=rel, kind="dir", mode=mode, mtime=mtime)
                    )
                    stack.append((Path(de.path), rel))
                elif stat.S_ISREG(st.st_mode):
                    digest, size = blob_digest_file(de.path, expected_size=st.st_size)
                    entries.append(
                        ManifestEntry(
                            path=rel,
                            kind="file",
                            mode=mode,
                            mtime=mtime,
                            size=size,
                            digest=digest,
                        )
                    )
                elif stat.S_ISLNK(st.st_mode):
                    entries.append(
                        ManifestEntry(
                            path=rel,
                            kind="symlink",
                            mode=mode,
                            mtime=mtime,
                            target=os.readlink(de.path),
                        )
                    )
                else:
                    raise ValueError(f"unsupported file type at {rel!r}: mode={oct(st.st_mode)}")
    entries.sort(key=lambda e: e.path.encode("utf-8"))
    return entries


def verify(tree_dir: str | Path, manifest: TreeManifest) -> None:
    """Recheck tree_dir against manifest, raising AssertionError on any difference."""
    actual = scan_tree_manifest(tree_dir)
    expected = sorted(manifest.entries, key=lambda e: e.path.encode("utf-8"))
    if actual == expected:
        return
    act_map = {e.path: e for e in actual}
    exp_map = {e.path: e for e in expected}
    missing = sorted(exp_map.keys() - act_map.keys())
    extra = sorted(act_map.keys() - exp_map.keys())
    diffs: list[str] = []
    if missing:
        diffs.append(f"missing paths ({len(missing)}): {missing[:5]}")
    if extra:
        diffs.append(f"extra paths ({len(extra)}): {extra[:5]}")
    for path in sorted(exp_map.keys() & act_map.keys()):
        if exp_map[path] != act_map[path]:
            diffs.append(f"{path}: expected {exp_map[path]} != actual {act_map[path]}")
            if len(diffs) >= 8:
                break
    raise AssertionError("tree verification failed: " + "; ".join(diffs))


def _main() -> int:
    ap = argparse.ArgumentParser(description="Generate and optionally verify a benchmark tree.")
    ap.add_argument("--tree", choices=("small", "mixed"), required=True)
    ap.add_argument("--out", required=True, help="Output directory for generated tree")
    ap.add_argument("--manifest", help="Optional path to write manifest JSON")
    ap.add_argument("--seed", type=int, default=1)
    ap.add_argument("--scale", type=float, default=1.0)
    ap.add_argument("--verify", action="store_true")
    args = ap.parse_args()

    manifest = generate_tree(
        args.tree,
        args.out,
        seed=args.seed,
        scale=args.scale,
        manifest_path=args.manifest,
    )
    if args.verify:
        verify(args.out, manifest)
    total_bytes = sum(e.size or 0 for e in manifest.entries if e.kind == "file")
    n_files = sum(1 for e in manifest.entries if e.kind == "file")
    n_dirs = sum(1 for e in manifest.entries if e.kind == "dir")
    print(f"generated {args.tree} (scale={args.scale}): {n_files} files, {n_dirs} dirs, {total_bytes} bytes")
    return 0


if __name__ == "__main__":
    raise SystemExit(_main())
