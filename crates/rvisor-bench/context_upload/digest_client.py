"""Per-file digest context upload client with optional racy-safe on-disk stat cache."""

from __future__ import annotations

from dataclasses import dataclass
import json
import os
from pathlib import Path
import stat
import struct
from typing import Any, Iterator

from trees import blob_digest_file
from wire import (
    MAX_CONTEXT_ENTRIES,
    MAX_JSON_BODY_BYTES,
    MAX_MISSING_DIGESTS,
    MAX_PUT_FILE_BYTES,
    MAX_PUT_FILES_COUNT,
    MAX_PUT_FILES_TOTAL_BYTES,
    PhaseTimer,
    UploadResult,
    WireClient,
    WireError,
    probe_server_cpu_us,
)

STREAM_CHUNK_SIZE = 65536
_STAT_CACHE_VERSION = 1


def _is_racy_mtime(file_mtime_ns: int, cache_mtime_ns: int) -> bool:
    """Apply git's racy-clean rule: do not trust entries modified in or after the cache's tick."""
    if cache_mtime_ns <= 0:
        return True
    if file_mtime_ns >= cache_mtime_ns:
        return True
    # Whole-second filesystems report nsec == 0: same whole second as the cache is racy.
    if (file_mtime_ns % 1_000_000_000 == 0) and (
        file_mtime_ns // 1_000_000_000 >= cache_mtime_ns // 1_000_000_000
    ):
        return True
    return False


class StatCache:
    """On-disk (path -> size, mtime_ns, ino, digest) cache with git's racy-clean check."""

    def __init__(
        self,
        entries: dict[str, tuple[int, int, int, str]] | None = None,
        cache_mtime_ns: int = 0,
    ) -> None:
        self._entries: dict[str, tuple[int, int, int, str]] = entries or {}
        self.cache_mtime_ns = cache_mtime_ns

    @classmethod
    def load(cls, path: str | Path) -> StatCache:
        p = Path(path)
        if not p.exists():
            return cls()
        st = os.stat(p)
        try:
            raw = json.loads(p.read_text(encoding="utf-8"))
        except (OSError, json.JSONDecodeError):
            return cls()
        if not isinstance(raw, dict) or raw.get("version") != _STAT_CACHE_VERSION:
            return cls()
        raw_entries = raw.get("entries")
        if not isinstance(raw_entries, dict):
            return cls()
        parsed: dict[str, tuple[int, int, int, str]] = {}
        for rel, vals in raw_entries.items():
            if (
                isinstance(rel, str)
                and isinstance(vals, list)
                and len(vals) == 4
                and isinstance(vals[0], int)
                and isinstance(vals[1], int)
                and isinstance(vals[2], int)
                and isinstance(vals[3], str)
                and len(vals[3]) == 64
            ):
                parsed[rel] = (vals[0], vals[1], vals[2], vals[3])
        return cls(entries=parsed, cache_mtime_ns=st.st_mtime_ns)

    def lookup(self, rel_path: str, st: os.stat_result) -> str | None:
        rec = self._entries.get(rel_path)
        if rec is None:
            return None
        size, mtime_ns, ino, digest = rec
        if st.st_size != size or st.st_mtime_ns != mtime_ns or st.st_ino != ino:
            return None
        if _is_racy_mtime(st.st_mtime_ns, self.cache_mtime_ns):
            return None
        return digest

    @staticmethod
    def save(path: str | Path, entries: dict[str, tuple[int, int, int, str]]) -> None:
        p = Path(path)
        p.parent.mkdir(parents=True, exist_ok=True)
        payload = json.dumps(
            {
                "version": _STAT_CACHE_VERSION,
                "entries": {k: list(v) for k, v in entries.items()},
            },
            separators=(",", ":"),
        )
        tmp = p.parent / f".{p.name}.{os.getpid()}.tmp"
        try:
            tmp.write_text(payload, encoding="utf-8")
            os.replace(tmp, p)
        except Exception:
            if tmp.exists():
                tmp.unlink()
            raise


@dataclass(frozen=True)
class _ScannedEntry:
    path: str
    full_path: Path
    kind: str  # "file" | "dir" | "symlink"
    mode: int
    mtime: int
    mtime_ns: int
    size: int
    ino: int
    target: str | None = None


def _scan_tree(tree_dir: str | Path) -> list[_ScannedEntry]:
    root = Path(tree_dir)
    entries: list[_ScannedEntry] = []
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
                    entries.append(
                        _ScannedEntry(
                            path=rel,
                            full_path=Path(de.path),
                            kind="dir",
                            mode=mode,
                            mtime=mtime,
                            mtime_ns=st.st_mtime_ns,
                            size=0,
                            ino=st.st_ino,
                        )
                    )
                    stack.append((Path(de.path), rel))
                elif stat.S_ISREG(st.st_mode):
                    entries.append(
                        _ScannedEntry(
                            path=rel,
                            full_path=Path(de.path),
                            kind="file",
                            mode=mode,
                            mtime=mtime,
                            mtime_ns=st.st_mtime_ns,
                            size=st.st_size,
                            ino=st.st_ino,
                        )
                    )
                elif stat.S_ISLNK(st.st_mode):
                    entries.append(
                        _ScannedEntry(
                            path=rel,
                            full_path=Path(de.path),
                            kind="symlink",
                            mode=mode,
                            mtime=mtime,
                            mtime_ns=st.st_mtime_ns,
                            size=0,
                            ino=st.st_ino,
                            target=os.readlink(de.path),
                        )
                    )
                else:
                    raise ValueError(f"unsupported file type at {rel!r}: mode={oct(st.st_mode)}")
    entries.sort(key=lambda e: e.path.encode("utf-8"))
    return entries


def batch_missing_digests(
    digests: list[str],
    *,
    max_digests: int = MAX_MISSING_DIGESTS,
    max_json_bytes: int = MAX_JSON_BODY_BYTES,
) -> list[list[str]]:
    """Deduplicate digests and split them into batches under server limits."""
    seen: set[str] = set()
    unique: list[str] = []
    for d in digests:
        if d not in seen:
            seen.add(d)
            unique.append(d)

    # Each entry in {"digests":["<64hex>",...]} is 67 bytes plus 16 bytes wrapper.
    max_by_bytes = max(1, (max_json_bytes - 64) // 67)
    limit = min(max_digests, max_by_bytes)
    return [unique[i : i + limit] for i in range(0, len(unique), limit)]


def batch_put_files(
    files: list[tuple[Path, int]],
    *,
    max_count: int = MAX_PUT_FILES_COUNT,
    max_total_bytes: int = MAX_PUT_FILES_TOTAL_BYTES,
    max_file_bytes: int = MAX_PUT_FILE_BYTES,
) -> list[list[tuple[Path, int]]]:
    """Partition files to upload into PUT /v1/contexts/files batches under server limits."""
    batches: list[list[tuple[Path, int]]] = []
    cur: list[tuple[Path, int]] = []
    cur_bytes = 0
    for path, size in files:
        if size > max_file_bytes:
            raise ValueError(
                f"file {path} ({size} bytes) exceeds max single-file limit of {max_file_bytes} bytes"
            )
        if cur and (len(cur) >= max_count or cur_bytes + size > max_total_bytes):
            batches.append(cur)
            cur = []
            cur_bytes = 0
        cur.append((path, size))
        cur_bytes += size
    if cur:
        batches.append(cur)
    return batches


def iter_files_stream(
    files: list[tuple[Path, int]],
    *,
    timer: PhaseTimer | None = None,
    chunk_size: int = STREAM_CHUNK_SIZE,
) -> Iterator[bytes]:
    """Stream <u32_le len><bytes> frames without buffering large files whole.

    Fails loudly if any file changes size while being read.
    """
    pending = bytearray()

    def _emit(data: bytes) -> Iterator[bytes]:
        if not data:
            return
        if not pending and len(data) >= chunk_size:
            yield data
            return
        pending.extend(data)
        if len(pending) >= chunk_size:
            out = bytes(pending)
            pending.clear()
            yield out

    for path, expected_size in files:
        if expected_size < 0 or expected_size > MAX_PUT_FILE_BYTES:
            raise ValueError(
                f"invalid file length {expected_size} for {path} (limit {MAX_PUT_FILE_BYTES})"
            )
        yield from _emit(struct.pack("<I", expected_size))
        total_read = 0
        if timer is not None:
            with timer.use("read"):
                fh = open(path, "rb")
        else:
            fh = open(path, "rb")
        try:
            while True:
                if timer is not None:
                    with timer.use("read"):
                        block = fh.read(chunk_size)
                else:
                    block = fh.read(chunk_size)
                if not block:
                    break
                total_read += len(block)
                if total_read > expected_size:
                    raise RuntimeError(
                        f"file grew while streaming {path}: expected {expected_size}, read {total_read}"
                    )
                yield from _emit(block)
        finally:
            fh.close()
        if total_read != expected_size:
            raise RuntimeError(
                f"file shrunk while streaming {path}: expected {expected_size}, read {total_read}"
            )

    if pending:
        yield bytes(pending)
        pending.clear()


def upload_digests(
    client: WireClient,
    tree_dir: str | Path,
    *,
    stat_cache_path: str | Path | None = None,
    cpu_us_before: int | None = None,
) -> UploadResult:
    """Upload tree_dir via missing -> files -> commit, optionally using an on-disk stat cache."""
    if cpu_us_before is None:
        cpu_us_before = (
            client.last_cpu_us
            if client.last_cpu_us is not None
            else probe_server_cpu_us(client.base_url)
        )
    client.reset_counters()

    timer = PhaseTimer("walk")
    cache = StatCache.load(stat_cache_path) if stat_cache_path is not None else None
    scanned = _scan_tree(tree_dir)
    if len(scanned) > MAX_CONTEXT_ENTRIES:
        raise RuntimeError(
            f"tree has {len(scanned)} entries, exceeding limit of {MAX_CONTEXT_ENTRIES}"
        )

    file_digests: dict[str, str] = {}
    new_cache_entries: dict[str, tuple[int, int, int, str]] = {}
    files_hashed = 0
    regular_entries: list[_ScannedEntry] = []

    for entry in scanned:
        if entry.kind != "file":
            continue
        regular_entries.append(entry)
        cached_digest: str | None = None
        if cache is not None:
            rec = cache._entries.get(entry.path)
            if (
                rec is not None
                and entry.size == rec[0]
                and entry.mtime_ns == rec[1]
                and entry.ino == rec[2]
                and not _is_racy_mtime(entry.mtime_ns, cache.cache_mtime_ns)
            ):
                cached_digest = rec[3]
        if cached_digest is not None:
            digest = cached_digest
        else:
            digest, _ = blob_digest_file(
                entry.full_path, expected_size=entry.size, timer=timer
            )
            files_hashed += 1
        file_digests[entry.path] = digest
        new_cache_entries[entry.path] = (entry.size, entry.mtime_ns, entry.ino, digest)

    missing_set: set[str] = set()
    if regular_entries:
        all_digests = [file_digests[e.path] for e in regular_entries]
        for batch in batch_missing_digests(all_digests):
            with timer.use("send"):
                body = json.dumps({"digests": batch}, separators=(",", ":")).encode("utf-8")
            resp = client.request(
                "POST",
                "/v1/contexts/missing",
                body=body,
                headers={"Content-Type": "application/json"},
                timer=timer,
            )
            if resp.status != 200:
                raise WireError(
                    f"POST /v1/contexts/missing failed with HTTP {resp.status}: "
                    f"{resp.body.decode('utf-8', 'replace')}",
                    status=resp.status,
                    body=resp.body,
                )
            with timer.use("wait"):
                doc = resp.json()
            missing_list = doc.get("missing")
            if not isinstance(missing_list, list):
                raise WireError(f"invalid missing response: {doc!r}", status=resp.status)
            missing_set.update(str(d) for d in missing_list)

    files_to_send: list[tuple[Path, int]] = []
    sent_digests: set[str] = set()
    files_sent = 0
    file_bytes_sent = 0
    files_skipped = 0
    file_bytes_skipped = 0

    for entry in regular_entries:
        digest = file_digests[entry.path]
        if digest in missing_set and digest not in sent_digests:
            sent_digests.add(digest)
            files_to_send.append((entry.full_path, entry.size))
            files_sent += 1
            file_bytes_sent += entry.size
        else:
            files_skipped += 1
            file_bytes_skipped += entry.size

    for batch in batch_put_files(files_to_send):
        expected_count = len(batch)
        expected_bytes = sum(sz for _, sz in batch)
        # Do not set Transfer-Encoding: http.client sets chunked automatically for iterables.
        resp = client.request(
            "PUT",
            "/v1/contexts/files",
            body_factory=lambda b=batch: iter_files_stream(b, timer=timer),
            timer=timer,
        )
        if resp.status != 200:
            raise WireError(
                f"PUT /v1/contexts/files failed with HTTP {resp.status}: "
                f"{resp.body.decode('utf-8', 'replace')}",
                status=resp.status,
                body=resp.body,
            )
        with timer.use("wait"):
            doc = resp.json()
        if doc.get("stored") != expected_count or doc.get("bytes") != expected_bytes:
            raise WireError(
                f"PUT /v1/contexts/files mismatch: sent ({expected_count}, {expected_bytes}), "
                f"server reported {doc!r}",
                status=resp.status,
            )

    with timer.use("send"):
        manifest_entries: list[dict[str, Any]] = []
        for entry in scanned:
            if entry.kind == "file":
                manifest_entries.append(
                    {
                        "path": entry.path,
                        "mode": entry.mode & 0o7777,
                        "mtime": entry.mtime,
                        "kind": "file",
                        "size": entry.size,
                        "digest": file_digests[entry.path],
                    }
                )
            elif entry.kind == "dir":
                manifest_entries.append(
                    {
                        "path": entry.path,
                        "mode": entry.mode & 0o7777,
                        "mtime": entry.mtime,
                        "kind": "dir",
                    }
                )
            else:
                manifest_entries.append(
                    {
                        "path": entry.path,
                        "mode": entry.mode & 0o7777,
                        "mtime": entry.mtime,
                        "kind": "symlink",
                        "target": entry.target,
                    }
                )
        commit_body = json.dumps(
            {"entries": manifest_entries}, separators=(",", ":")
        ).encode("utf-8")
        if len(commit_body) > MAX_JSON_BODY_BYTES:
            raise RuntimeError(
                f"commit JSON body ({len(commit_body)} bytes) exceeds limit of {MAX_JSON_BODY_BYTES} bytes"
            )

    resp = client.request(
        "POST",
        "/v1/contexts/commit",
        body=commit_body,
        headers={"Content-Type": "application/json"},
        timer=timer,
    )
    if resp.status == 409:
        with timer.use("wait"):
            doc = resp.json()
        absent = doc.get("missing", [])
        raise WireError(
            f"POST /v1/contexts/commit returned 409 Conflict; missing digests ({len(absent)}): {absent}",
            status=409,
            body=resp.body,
        )
    if resp.status != 200:
        raise WireError(
            f"POST /v1/contexts/commit failed with HTTP {resp.status}: "
            f"{resp.body.decode('utf-8', 'replace')}",
            status=resp.status,
            body=resp.body,
        )
    with timer.use("wait"):
        doc = resp.json()
    context_id = doc.get("context")
    if not isinstance(context_id, str) or len(context_id) != 64:
        raise WireError(f"invalid context id in commit response: {doc!r}", status=resp.status)
    if resp.cpu_us is None:
        raise WireError("POST /v1/contexts/commit response missing x-rvisor-cpu-us header")

    if stat_cache_path is not None:
        with timer.use("walk"):
            StatCache.save(stat_cache_path, new_cache_entries)

    total_wall_s, total_cpu_s, phases = timer.finish()
    return UploadResult(
        context_id=context_id,
        wire_bytes_sent=client.bytes_sent,
        wire_bytes_received=client.bytes_received,
        requests=client.requests,
        reconnects=client.reconnects,
        server_cpu_us=max(0, resp.cpu_us - cpu_us_before),
        server_cpu_before_us=cpu_us_before,
        server_cpu_after_us=resp.cpu_us,
        store_put_bytes=client.total_store_put_bytes,
        files_sent=files_sent,
        file_bytes_sent=file_bytes_sent,
        files_skipped=files_skipped,
        file_bytes_skipped=file_bytes_skipped,
        files_hashed=files_hashed,
        total_wall_s=total_wall_s,
        total_cpu_s=total_cpu_s,
        phases=phases,
    )
