"""Per-file digest context upload client with optional racy-safe on-disk stat cache."""

from __future__ import annotations

from contextlib import nullcontext
import json
import os
from pathlib import Path
import struct
import time
from typing import Any, Iterator

from trees import WalkEntry, blob_digest_file, walk_tree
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
    coalesce_chunks,
    probe_server_cpu_us,
    require_upload_headers,
)

STREAM_CHUNK_SIZE = 65536
_STAT_CACHE_VERSION = 2

CacheRecord = tuple[int, int, int, int, int, str]  # (size, mtime_ns, ctime_ns, dev, ino, digest)


def _is_racy(mtime_ns: int, ctime_ns: int, cutoff_ns: int) -> bool:
    if cutoff_ns <= 0:
        return True
    cutoff_s = cutoff_ns // 1_000_000_000
    return (mtime_ns // 1_000_000_000) >= cutoff_s or (ctime_ns // 1_000_000_000) >= cutoff_s


class StatCache:
    """On-disk (path -> size, mtime_ns, ctime_ns, dev, ino, digest) cache."""

    def __init__(
        self,
        entries: dict[str, CacheRecord] | None = None,
        cache_mtime_ns: int = 0,
        scan_start_ns: int = 0,
    ) -> None:
        self._entries: dict[str, CacheRecord] = entries or {}
        self.cache_mtime_ns = cache_mtime_ns
        self.scan_start_ns = scan_start_ns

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
        scan_start_ns = raw.get("scan_start_ns")
        if type(scan_start_ns) is not int or scan_start_ns <= 0:
            return cls()
        raw_entries = raw.get("entries")
        if not isinstance(raw_entries, dict):
            return cls()
        parsed: dict[str, CacheRecord] = {}
        for rel, vals in raw_entries.items():
            if (
                isinstance(rel, str)
                and isinstance(vals, list)
                and len(vals) == 6
                and all(type(v) is int for v in vals[:5])
                and isinstance(vals[5], str)
                and len(vals[5]) == 64
            ):
                parsed[rel] = (vals[0], vals[1], vals[2], vals[3], vals[4], vals[5])
        return cls(entries=parsed, cache_mtime_ns=st.st_mtime_ns, scan_start_ns=scan_start_ns)

    def lookup(self, entry: WalkEntry) -> str | None:
        rec = self._entries.get(entry.path)
        if rec is None:
            return None
        size, mtime_ns, ctime_ns, dev, ino, digest = rec
        if (
            entry.size != size
            or entry.mtime_ns != mtime_ns
            or entry.ctime_ns != ctime_ns
            or entry.dev != dev
            or entry.ino != ino
        ):
            return None
        if _is_racy(entry.mtime_ns, entry.ctime_ns, min(self.scan_start_ns, self.cache_mtime_ns)):
            return None
        return digest

    @staticmethod
    def save(path: str | Path, entries: dict[str, CacheRecord], scan_start_ns: int) -> None:
        p = Path(path)
        p.parent.mkdir(parents=True, exist_ok=True)
        payload = json.dumps(
            {
                "version": _STAT_CACHE_VERSION,
                "scan_start_ns": scan_start_ns,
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


def batch_missing_digests(
    digests: list[str],
    *,
    max_digests: int = MAX_MISSING_DIGESTS,
    max_json_bytes: int = MAX_JSON_BODY_BYTES,
) -> list[list[str]]:
    seen: set[str] = set()
    unique: list[str] = []
    for d in digests:
        if d not in seen:
            seen.add(d)
            unique.append(d)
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


def _raw_files_chunks(
    files: list[tuple[Path, int]], timer: PhaseTimer | None, chunk_size: int
) -> Iterator[bytes]:
    use_read = (lambda: timer.use("read")) if timer is not None else nullcontext
    for path, expected_size in files:
        if expected_size < 0 or expected_size > MAX_PUT_FILE_BYTES:
            raise ValueError(
                f"invalid file length {expected_size} for {path} (limit {MAX_PUT_FILE_BYTES})"
            )
        yield struct.pack("<I", expected_size)
        total_read = 0
        with use_read():
            fh = open(path, "rb")
        try:
            while True:
                with use_read():
                    block = fh.read(chunk_size)
                if not block:
                    break
                total_read += len(block)
                if total_read > expected_size:
                    raise RuntimeError(
                        f"file grew while streaming {path}: expected {expected_size}, read {total_read}"
                    )
                yield block
        finally:
            fh.close()
        if total_read != expected_size:
            raise RuntimeError(
                f"file shrunk while streaming {path}: expected {expected_size}, read {total_read}"
            )


def iter_files_stream(
    files: list[tuple[Path, int]],
    *,
    timer: PhaseTimer | None = None,
    chunk_size: int = STREAM_CHUNK_SIZE,
) -> Iterator[bytes]:
    return coalesce_chunks(_raw_files_chunks(files, timer, chunk_size), chunk_size)


def upload_digests(
    client: WireClient,
    tree_dir: str | Path,
    *,
    stat_cache_path: str | Path | None = None,
    cpu_us_before: int | None = None,
) -> UploadResult:
    if cpu_us_before is None:
        cpu_us_before = (
            client.last_cpu_us
            if client.last_cpu_us is not None
            else probe_server_cpu_us(client.base_url)
        )
    client.reset_counters()

    timer = PhaseTimer("walk")
    cache = StatCache.load(stat_cache_path) if stat_cache_path is not None else None
    scan_start_ns = time.time_ns()
    scanned = walk_tree(tree_dir)
    if len(scanned) > MAX_CONTEXT_ENTRIES:
        raise RuntimeError(
            f"tree has {len(scanned)} entries, exceeding limit of {MAX_CONTEXT_ENTRIES}"
        )

    file_digests: dict[str, str] = {}
    new_cache_entries: dict[str, CacheRecord] = {}
    files_hashed = 0
    regular_entries: list[WalkEntry] = []

    for entry in scanned:
        if entry.kind != "file":
            continue
        regular_entries.append(entry)
        cached = cache.lookup(entry) if cache is not None else None
        if cached is not None:
            digest = cached
        else:
            digest, _ = blob_digest_file(entry.full_path, expected_size=entry.size, timer=timer)
            files_hashed += 1
        file_digests[entry.path] = digest
        new_cache_entries[entry.path] = (
            entry.size,
            entry.mtime_ns,
            entry.ctime_ns,
            entry.dev,
            entry.ino,
            digest,
        )

    missing_set: set[str] = set()
    if regular_entries:
        for batch in batch_missing_digests([file_digests[e.path] for e in regular_entries]):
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
            require_upload_headers(resp, "POST /v1/contexts/missing")
            with timer.use("wait"):
                doc = resp.json()
            missing_list = doc.get("missing")
            if not isinstance(missing_list, list):
                raise WireError(f"invalid missing response: {doc!r}", status=resp.status)
            missing_set.update(str(d) for d in missing_list)

    files_to_send: list[tuple[Path, int]] = []
    sent_digests: set[str] = set()
    files_sent = file_bytes_sent = files_skipped = file_bytes_skipped = 0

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
        require_upload_headers(resp, "PUT /v1/contexts/files")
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
            item: dict[str, Any] = {
                "path": entry.path,
                "mode": entry.mode & 0o7777,
                "mtime": entry.mtime,
                "kind": entry.kind,
            }
            if entry.kind == "file":
                item["size"] = entry.size
                item["digest"] = file_digests[entry.path]
            elif entry.kind == "symlink":
                item["target"] = entry.target
            manifest_entries.append(item)
        commit_body = json.dumps({"entries": manifest_entries}, separators=(",", ":")).encode(
            "utf-8"
        )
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
    cpu_us, _ = require_upload_headers(resp, "POST /v1/contexts/commit")
    with timer.use("wait"):
        doc = resp.json()
    context_id = doc.get("context")
    if not isinstance(context_id, str) or len(context_id) != 64:
        raise WireError(f"invalid context id in commit response: {doc!r}", status=resp.status)

    if stat_cache_path is not None:
        with timer.use("walk"):
            StatCache.save(stat_cache_path, new_cache_entries, scan_start_ns)

    total_wall_s, total_cpu_s, phases = timer.finish()
    return UploadResult(
        context_id=context_id,
        wire_bytes_sent=client.bytes_sent,
        wire_bytes_received=client.bytes_received,
        requests=client.requests,
        reconnects=client.reconnects,
        server_cpu_us=max(0, cpu_us - cpu_us_before),
        server_cpu_before_us=cpu_us_before,
        server_cpu_after_us=cpu_us,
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
