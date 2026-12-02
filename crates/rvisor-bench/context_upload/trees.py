"""Deterministic synthetic build-context trees, blob digests, walking, mutations, and verification."""

from __future__ import annotations

from contextlib import nullcontext
from dataclasses import dataclass
import hashlib
import json
import math
import os
from pathlib import Path
import stat
import struct
import time
from typing import Any, Iterator

from wire import PhaseTimer

BLOB_DOMAIN_PREFIX = b"rvisor-blob-v1\x00"
BLOB_CLASS_DATA = 0x00
LEAF_SIZE = 65536
BASE_MTIME = 1_700_000_000
DIR_MODE = 0o755
FILE_MODE = 0o644
EXEC_FILE_MODE = 0o755

_MIB = 1024 * 1024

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


@dataclass(frozen=True)
class WalkEntry:
    path: str
    full_path: Path
    kind: str  # "file" | "dir" | "symlink"
    mode: int
    mtime: int
    mtime_ns: int
    ctime_ns: int
    size: int
    dev: int
    ino: int
    target: str | None = None


def walk_tree(tree_dir: str | Path) -> list[WalkEntry]:
    """Walk tree_dir (excluding root) and return entries sorted by UTF-8 path bytes."""
    root = Path(tree_dir)
    entries: list[WalkEntry] = []
    stack: list[tuple[Path, str]] = [(root, "")]
    while stack:
        cur, prefix = stack.pop()
        with os.scandir(cur) as it:
            for de in it:
                rel = f"{prefix}/{de.name}" if prefix else de.name
                st = os.lstat(de.path)
                mode = stat.S_IMODE(st.st_mode)
                mtime = st.st_mtime_ns // 1_000_000_000
                if stat.S_ISDIR(st.st_mode):
                    kind, size, target = "dir", 0, None
                    stack.append((Path(de.path), rel))
                elif stat.S_ISREG(st.st_mode):
                    kind, size, target = "file", st.st_size, None
                elif stat.S_ISLNK(st.st_mode):
                    kind, size, target = "symlink", 0, os.readlink(de.path)
                else:
                    raise ValueError(f"unsupported file type at {rel!r}: mode={oct(st.st_mode)}")
                entries.append(
                    WalkEntry(
                        path=rel,
                        full_path=Path(de.path),
                        kind=kind,
                        mode=mode,
                        mtime=mtime,
                        mtime_ns=st.st_mtime_ns,
                        ctime_ns=st.st_ctime_ns,
                        size=size,
                        dev=st.st_dev,
                        ino=st.st_ino,
                        target=target,
                    )
                )
    entries.sort(key=lambda e: e.path.encode("utf-8"))
    return entries


def warm_tree_pages(tree_dir: str | Path) -> None:
    """Read every regular file once (unmeasured) to prime the host page cache."""
    for entry in walk_tree(tree_dir):
        if entry.kind == "file":
            with open(entry.full_path, "rb") as fh:
                while fh.read(LEAF_SIZE):
                    pass


def wait_out_the_second() -> None:
    """Sleep (unmeasured) into the next wall-clock second: a stat cache trusts no file changed in the second its scan began."""
    time.sleep(1.05 - time.time() % 1.0)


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
            take = min(LEAF_SIZE - len(self._buf), n)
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
    if expected_size is None:
        expected_size = os.lstat(path).st_size
    hasher = LeafHasher(expected_size)
    total = 0
    use_read = (lambda: timer.use("read")) if timer is not None else nullcontext
    use_hash = (lambda: timer.use("hash")) if timer is not None else nullcontext
    with use_read():
        fh = open(path, "rb")
    try:
        while True:
            with use_read():
                chunk = fh.read(LEAF_SIZE)
            if not chunk:
                break
            total += len(chunk)
            if total > expected_size:
                raise RuntimeError(
                    f"file grew while reading {path}: expected {expected_size}, read {total}"
                )
            with use_hash():
                hasher.update(chunk)
    finally:
        fh.close()
    if total != expected_size:
        raise RuntimeError(
            f"file shrunk while reading {path}: expected {expected_size}, read {total}"
        )
    with use_hash():
        digest = hasher.hexdigest()
    return digest, total


def _hash_u64(seed: int, tag: bytes, index: int) -> int:
    h = hashlib.sha256(struct.pack("<QQ", seed & 0xFFFFFFFFFFFFFFFF, index) + tag).digest()
    return struct.unpack_from("<Q", h, 0)[0]


def _incompressible_chunks(seed: int, file_id: int, size: int) -> Iterator[bytes]:
    remaining, counter, s = size, 0, seed & 0xFFFFFFFFFFFFFFFF
    while remaining > 0:
        n = min(LEAF_SIZE, remaining)
        yield hashlib.shake_128(struct.pack("<QQQ", s, file_id, counter)).digest(n)
        remaining -= n
        counter += 1


def _text_chunks(seed: int, file_id: int, size: int) -> Iterator[bytes]:
    remaining, s = size, seed & 0xFFFFFFFFFFFFFFFF
    header = f"// rvisor-context seed={s} id={file_id}\n".encode("ascii")
    if remaining <= len(header):
        yield header[:remaining]
        return
    buf = bytearray(header)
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


@dataclass(frozen=True)
class TreeManifest:
    tree: str
    seed: int
    scale: float
    entries: list[ManifestEntry]
    small_files: list[str]
    large_files: list[str]
    file_specs: dict[str, tuple[int, int, bool]]

    def to_dict(self) -> dict[str, Any]:
        return {
            "tree": self.tree,
            "seed": self.seed,
            "scale": self.scale,
            "entries": [e.to_dict() for e in self.entries],
            "small_files": list(self.small_files),
            "large_files": list(self.large_files),
            "file_specs": {k: [v[0], v[1], v[2]] for k, v in self.file_specs.items()},
        }


def manifest_fingerprint(entries: list[ManifestEntry] | list[dict[str, Any]]) -> tuple[str, str]:
    tree_h = hashlib.sha256()
    files_h = hashlib.sha256()
    for item in entries:
        d = item.to_dict() if isinstance(item, ManifestEntry) else item
        tree_h.update(json.dumps(d, sort_keys=True, separators=(",", ":")).encode("utf-8"))
        tree_h.update(b"\n")
        if d.get("kind") == "file":
            files_h.update(f"{d['path']}\0{d['digest']}\n".encode("utf-8"))
    return tree_h.hexdigest(), files_h.hexdigest()


def _write_streamed_file(
    full_path: Path, chunks: Iterator[bytes], size: int, mode: int, mtime: int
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
    return raw if size_mult == 1.0 else max(1024, int(round(raw * size_mult)))


def _make_dir_layout(n_dirs: int) -> tuple[list[str], list[str]]:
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
) -> TreeManifest:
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

    if tree_kind == "small":
        n_files = max(1, int(round(20_000 * scale)))
        n_dirs = max(1, int(round(400 * scale)))
        all_dirs, leaf_dirs = _make_dir_layout(n_dirs)
        for rel_dir in all_dirs:
            dpath = root / rel_dir
            dpath.mkdir(parents=True, exist_ok=True)
            os.chmod(dpath, DIR_MODE)
            entries.append(ManifestEntry(rel_dir, "dir", DIR_MODE, BASE_MTIME))
        for i in range(n_files):
            rel_path = f"{leaf_dirs[i % len(leaf_dirs)]}/f{i:05d}.txt"
            size = _small_file_size(seed, i)
            mode = EXEC_FILE_MODE if (i % 20 == 0) else FILE_MODE
            file_id = i + 1
            digest = _write_streamed_file(
                root / rel_path, _text_chunks(seed, file_id, size), size, mode, BASE_MTIME
            )
            entries.append(
                ManifestEntry(rel_path, "file", mode, BASE_MTIME, size=size, digest=digest)
            )
            small_files.append(rel_path)
            file_specs[rel_path] = (file_id, size, True)
    else:
        n_small = max(1, int(round(2_000 * scale)))
        n_large = max(2, int(round(40 * scale)))
        size_mult = (40.0 * scale) / n_large
        src_dirs = [f"src/pkg{j:02d}" for j in range(max(1, int(round(39 * scale))))]
        all_dirs = ["blobs", "src", *src_dirs]
        for rel_dir in all_dirs:
            dpath = root / rel_dir
            dpath.mkdir(parents=True, exist_ok=True)
            os.chmod(dpath, DIR_MODE)
            entries.append(ManifestEntry(rel_dir, "dir", DIR_MODE, BASE_MTIME))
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
                ManifestEntry(rel_path, "file", FILE_MODE, BASE_MTIME, size=size, digest=digest)
            )
            large_files.append(rel_path)
            file_specs[rel_path] = (file_id, size, False)
        for i in range(n_small):
            rel_path = f"{src_dirs[i % len(src_dirs)]}/mod{i:04d}.rs"
            size = _small_file_size(seed ^ 0xA5A5, i)
            mode = EXEC_FILE_MODE if (i % 20 == 0) else FILE_MODE
            file_id = i + 1
            digest = _write_streamed_file(
                root / rel_path, _text_chunks(seed, file_id, size), size, mode, BASE_MTIME
            )
            entries.append(
                ManifestEntry(rel_path, "file", mode, BASE_MTIME, size=size, digest=digest)
            )
            small_files.append(rel_path)
            file_specs[rel_path] = (file_id, size, True)

    for rel_dir in sorted(all_dirs, key=lambda p: p.count("/"), reverse=True):
        os.utime(root / rel_dir, (BASE_MTIME, BASE_MTIME))

    entries.sort(key=lambda e: e.path.encode("utf-8"))
    small_files.sort(key=lambda p: p.encode("utf-8"))
    large_files.sort(key=lambda p: p.encode("utf-8"))
    return TreeManifest(tree_kind, seed, scale, entries, small_files, large_files, file_specs)


def _replace_entry(manifest: TreeManifest, updated: ManifestEntry) -> TreeManifest:
    return TreeManifest(
        manifest.tree,
        manifest.seed,
        manifest.scale,
        [updated if e.path == updated.path else e for e in manifest.entries],
        list(manifest.small_files),
        list(manifest.large_files),
        dict(manifest.file_specs),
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
    tree_dir: str | Path, manifest: TreeManifest, seed: int
) -> tuple[TreeManifest, dict[str, Any]]:
    if not manifest.small_files:
        raise ValueError("manifest has no small files to mutate")
    idx = _hash_u64(seed, b"mutate-small", 0) % len(manifest.small_files)
    rel_path = manifest.small_files[idx]
    old = _entry_by_path(manifest, rel_path)
    assert old.size is not None and old.digest is not None
    new_size = _small_file_size(seed ^ 0x55AA, idx + 777)
    if new_size == old.size:
        new_size = old.size + 17 if old.size < 8175 else old.size - 17
    new_mtime = old.mtime + 10
    new_digest = _write_streamed_file(
        Path(tree_dir) / rel_path,
        _text_chunks(seed ^ 0x9999, 50_000_000 + idx, new_size),
        new_size,
        old.mode,
        new_mtime,
    )
    updated = ManifestEntry(rel_path, "file", old.mode, new_mtime, size=new_size, digest=new_digest)
    return _replace_entry(manifest, updated), {
        "mutation": "small_edit",
        "path": rel_path,
        "old_size": old.size,
        "new_size": new_size,
        "old_digest": old.digest,
        "new_digest": new_digest,
        "old_mtime": old.mtime,
        "new_mtime": new_mtime,
    }


def mutate_large_middle(
    tree_dir: str | Path, manifest: TreeManifest, seed: int
) -> tuple[TreeManifest, dict[str, Any]]:
    if not manifest.large_files:
        raise ValueError("manifest has no large files to mutate")
    idx = _hash_u64(seed, b"mutate-middle", 0) % len(manifest.large_files)
    rel_path = manifest.large_files[idx]
    old = _entry_by_path(manifest, rel_path)
    assert old.size is not None and old.digest is not None
    patch_len = min(16, old.size)
    offset = max(0, (old.size // 2) - (patch_len // 2))
    full_path = Path(tree_dir) / rel_path
    with open(full_path, "r+b") as fh:
        fh.seek(offset)
        before = fh.read(patch_len)
        fh.seek(offset)
        fh.write(bytes(b ^ 0xA5 for b in before))
    new_mtime = old.mtime + 10
    os.utime(full_path, (new_mtime, new_mtime))
    new_digest, checked_size = blob_digest_file(full_path, expected_size=old.size)
    assert checked_size == old.size
    updated = ManifestEntry(rel_path, "file", old.mode, new_mtime, size=old.size, digest=new_digest)
    return _replace_entry(manifest, updated), {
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


def mutate_large_front_grow(
    tree_dir: str | Path, manifest: TreeManifest, seed: int
) -> tuple[TreeManifest, dict[str, Any]]:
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
    prefix = hashlib.sha256(
        struct.pack("<Q", seed & 0xFFFFFFFFFFFFFFFF) + b"front-grow"
    ).digest()[:16]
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
    updated = ManifestEntry(rel_path, "file", old.mode, new_mtime, size=new_size, digest=new_digest)
    return _replace_entry(manifest, updated), {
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


def mutate_all_mtimes(
    tree_dir: str | Path, manifest: TreeManifest, seed: int, *, delta: int = 100
) -> tuple[TreeManifest, dict[str, Any]]:
    del seed
    root = Path(tree_dir)
    new_entries: list[ManifestEntry] = []
    dirs: list[tuple[str, int]] = []
    for entry in manifest.entries:
        new_mtime = entry.mtime + delta
        new_entries.append(
            ManifestEntry(
                entry.path,
                entry.kind,
                entry.mode,
                new_mtime,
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
        manifest.tree,
        manifest.seed,
        manifest.scale,
        new_entries,
        list(manifest.small_files),
        list(manifest.large_files),
        dict(manifest.file_specs),
    )
    return updated, {"mutation": "mtimes", "delta_s": delta, "changed_entries": len(new_entries)}


def restore_tree_to_base(
    tree_dir: str | Path,
    base_manifest: TreeManifest,
    mutated_paths: set[str],
    mtimes_shifted: bool,
) -> None:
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
    entries: list[ManifestEntry] = []
    for e in walk_tree(tree_dir):
        if e.kind == "file":
            digest, size = blob_digest_file(e.full_path, expected_size=e.size)
            entries.append(ManifestEntry(e.path, "file", e.mode, e.mtime, size=size, digest=digest))
        elif e.kind == "dir":
            entries.append(ManifestEntry(e.path, "dir", e.mode, e.mtime))
        else:
            entries.append(ManifestEntry(e.path, "symlink", e.mode, e.mtime, target=e.target))
    return entries


def verify(tree_dir: str | Path, manifest: TreeManifest) -> None:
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
