"""Streamed tar context upload client (plain and zstd levels 1 and 3)."""

from __future__ import annotations

from dataclasses import dataclass
import os
from pathlib import Path
import platform
import stat
import tarfile
from typing import Any, Iterator

from wire import (
    MAX_CONTEXT_ENTRIES,
    PhaseTimer,
    UploadResult,
    WireClient,
    WireError,
    probe_server_cpu_us,
)

STREAM_CHUNK_SIZE = 65536
TAR_CODECS: tuple[str, ...] = ("none", "zstd-1", "zstd-3")


def zstd_available() -> tuple[bool, str | None]:
    """Return (available, reason_if_unavailable) for Python stdlib compression.zstd."""
    try:
        import compression.zstd  # type: ignore[import-not-found]  # noqa: F401
    except ImportError:
        return (
            False,
            f"compression.zstd is unavailable on Python {platform.python_version()} (requires 3.14+)",
        )
    return True, None


def codec_available(codec: str) -> tuple[bool, str | None]:
    if codec == "none":
        return True, None
    if codec in ("zstd-1", "zstd-3"):
        return zstd_available()
    return False, f"unknown tar codec {codec!r}"


@dataclass(frozen=True)
class WalkEntry:
    path: str
    full_path: Path
    kind: str  # "file" | "dir" | "symlink"
    mode: int
    mtime: int
    size: int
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
                    entries.append(
                        WalkEntry(
                            path=rel,
                            full_path=Path(de.path),
                            kind="dir",
                            mode=mode,
                            mtime=mtime,
                            size=0,
                        )
                    )
                    stack.append((Path(de.path), rel))
                elif stat.S_ISREG(st.st_mode):
                    entries.append(
                        WalkEntry(
                            path=rel,
                            full_path=Path(de.path),
                            kind="file",
                            mode=mode,
                            mtime=mtime,
                            size=st.st_size,
                        )
                    )
                elif stat.S_ISLNK(st.st_mode):
                    entries.append(
                        WalkEntry(
                            path=rel,
                            full_path=Path(de.path),
                            kind="symlink",
                            mode=mode,
                            mtime=mtime,
                            size=0,
                            target=os.readlink(de.path),
                        )
                    )
                else:
                    raise ValueError(f"unsupported file type at {rel!r}: mode={oct(st.st_mode)}")
    entries.sort(key=lambda e: e.path.encode("utf-8"))
    return entries


def _tar_header_bytes(entry: WalkEntry) -> bytes:
    ti = tarfile.TarInfo(name=entry.path)
    ti.uid = 0
    ti.gid = 0
    ti.uname = ""
    ti.gname = ""
    ti.mode = entry.mode & 0o7777
    ti.mtime = entry.mtime
    if entry.kind == "dir":
        ti.type = tarfile.DIRTYPE
        ti.size = 0
    elif entry.kind == "symlink":
        ti.type = tarfile.SYMTYPE
        ti.size = 0
        assert entry.target is not None
        ti.linkname = entry.target
    elif entry.kind == "file":
        ti.type = tarfile.REGTYPE
        ti.size = entry.size
    else:
        raise ValueError(f"unsupported entry kind: {entry.kind!r}")
    return ti.tobuf(tarfile.PAX_FORMAT, encoding="utf-8", errors="strict")


def iter_tar_stream(
    entries: list[WalkEntry],
    *,
    timer: PhaseTimer | None = None,
    chunk_size: int = STREAM_CHUNK_SIZE,
) -> Iterator[bytes]:
    """Stream a deterministic PAX tar archive in fixed-size chunks without buffering the whole archive."""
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

    for entry in entries:
        yield from _emit(_tar_header_bytes(entry))
        if entry.kind == "file":
            expected = entry.size
            total_read = 0
            if timer is not None:
                with timer.use("read"):
                    fh = open(entry.full_path, "rb")
            else:
                fh = open(entry.full_path, "rb")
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
                    if total_read > expected:
                        raise RuntimeError(
                            f"file grew while reading {entry.path}: expected {expected}, read {total_read}"
                        )
                    yield from _emit(block)
            finally:
                fh.close()
            if total_read != expected:
                raise RuntimeError(
                    f"file shrunk while reading {entry.path}: expected {expected}, read {total_read}"
                )
            pad = (-expected) & 511
            if pad:
                yield from _emit(b"\x00" * pad)

    # Standard 1024-byte EOF zero blocks.
    pending.extend(b"\x00" * 1024)
    if pending:
        yield bytes(pending)
        pending.clear()


def iter_encoded_tar_stream(
    entries: list[WalkEntry],
    *,
    codec: str = "none",
    timer: PhaseTimer | None = None,
    chunk_size: int = STREAM_CHUNK_SIZE,
) -> Iterator[bytes]:
    """Stream the tar archive either raw or zstd-compressed at level 1 or 3."""
    if codec == "none":
        yield from iter_tar_stream(entries, timer=timer, chunk_size=chunk_size)
        return

    if codec == "zstd-1":
        level = 1
    elif codec == "zstd-3":
        level = 3
    else:
        raise ValueError(f"unsupported tar codec: {codec!r}")

    ok, reason = zstd_available()
    if not ok:
        raise RuntimeError(reason or "zstd unavailable")

    import compression.zstd as std_zstd  # type: ignore[import-not-found]

    compressor: Any = std_zstd.ZstdCompressor(level=level)
    for raw_chunk in iter_tar_stream(entries, timer=timer, chunk_size=chunk_size):
        if timer is not None:
            with timer.use("compress"):
                out = compressor.compress(raw_chunk)
        else:
            out = compressor.compress(raw_chunk)
        if out:
            yield out

    if timer is not None:
        with timer.use("compress"):
            tail = compressor.flush()
    else:
        tail = compressor.flush()
    if tail:
        yield tail


def upload_tar(
    client: WireClient,
    tree_dir: str | Path,
    *,
    codec: str = "none",
    cpu_us_before: int | None = None,
) -> UploadResult:
    """Upload tree_dir via a single chunked PUT /v1/contexts/tar request."""
    ok, reason = codec_available(codec)
    if not ok:
        raise RuntimeError(reason or f"codec {codec!r} unavailable")

    if cpu_us_before is None:
        cpu_us_before = (
            client.last_cpu_us
            if client.last_cpu_us is not None
            else probe_server_cpu_us(client.base_url)
        )
    client.reset_counters()

    timer = PhaseTimer("walk")
    entries = walk_tree(tree_dir)
    if len(entries) > MAX_CONTEXT_ENTRIES:
        raise RuntimeError(
            f"tree has {len(entries)} entries, exceeding limit of {MAX_CONTEXT_ENTRIES}"
        )

    files_sent = 0
    file_bytes_sent = 0
    for e in entries:
        if e.kind == "file":
            files_sent += 1
            file_bytes_sent += e.size

    # Do not set Transfer-Encoding: http.client sets chunked automatically for iterables.
    headers: dict[str, str] = {}
    if codec.startswith("zstd"):
        headers["Content-Encoding"] = "zstd"

    resp = client.request(
        "PUT",
        "/v1/contexts/tar",
        body_factory=lambda: iter_encoded_tar_stream(entries, codec=codec, timer=timer),
        headers=headers,
        timer=timer,
    )
    if resp.status != 200:
        raise WireError(
            f"PUT /v1/contexts/tar failed with HTTP {resp.status}: "
            f"{resp.body.decode('utf-8', 'replace')}",
            status=resp.status,
            body=resp.body,
        )
    with timer.use("wait"):
        doc = resp.json()
    context_id = doc.get("context")
    if not isinstance(context_id, str) or len(context_id) != 64:
        raise WireError(f"invalid context id in tar response: {doc!r}", status=resp.status)
    if resp.cpu_us is None:
        raise WireError("PUT /v1/contexts/tar response missing x-rvisor-cpu-us header")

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
        files_skipped=0,
        file_bytes_skipped=0,
        files_hashed=0,
        total_wall_s=total_wall_s,
        total_cpu_s=total_cpu_s,
        phases=phases,
    )
