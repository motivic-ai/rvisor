"""Streamed tar context upload client (plain and zstd levels 1 and 3)."""

from __future__ import annotations

from contextlib import nullcontext
from pathlib import Path
import platform
import tarfile
from typing import Any, Iterator

from trees import WalkEntry, walk_tree
from wire import (
    MAX_CONTEXT_ENTRIES,
    PhaseTimer,
    UploadResult,
    WireClient,
    WireError,
    coalesce_chunks,
    probe_server_cpu_us,
    require_upload_headers,
)

STREAM_CHUNK_SIZE = 65536
TAR_CODECS: tuple[str, ...] = ("none", "zstd-1", "zstd-3")


def zstd_available() -> tuple[bool, str | None]:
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


def _raw_tar_chunks(
    entries: list[WalkEntry], timer: PhaseTimer | None, chunk_size: int
) -> Iterator[bytes]:
    use_read = (lambda: timer.use("read")) if timer is not None else nullcontext
    for entry in entries:
        yield _tar_header_bytes(entry)
        if entry.kind != "file":
            continue
        expected = entry.size
        total_read = 0
        with use_read():
            fh = open(entry.full_path, "rb")
        try:
            while True:
                with use_read():
                    block = fh.read(chunk_size)
                if not block:
                    break
                total_read += len(block)
                if total_read > expected:
                    raise RuntimeError(
                        f"file grew while reading {entry.path}: expected {expected}, read {total_read}"
                    )
                yield block
        finally:
            fh.close()
        if total_read != expected:
            raise RuntimeError(
                f"file shrunk while reading {entry.path}: expected {expected}, read {total_read}"
            )
        pad = (-expected) & 511
        if pad:
            yield b"\x00" * pad
    yield b"\x00" * 1024


def iter_tar_stream(
    entries: list[WalkEntry],
    *,
    timer: PhaseTimer | None = None,
    chunk_size: int = STREAM_CHUNK_SIZE,
) -> Iterator[bytes]:
    return coalesce_chunks(_raw_tar_chunks(entries, timer, chunk_size), chunk_size)


def iter_encoded_tar_stream(
    entries: list[WalkEntry],
    *,
    codec: str = "none",
    timer: PhaseTimer | None = None,
    chunk_size: int = STREAM_CHUNK_SIZE,
) -> Iterator[bytes]:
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

    use_compress = (lambda: timer.use("compress")) if timer is not None else nullcontext
    compressor: Any = std_zstd.ZstdCompressor(level=level)
    for raw_chunk in iter_tar_stream(entries, timer=timer, chunk_size=chunk_size):
        with use_compress():
            out = compressor.compress(raw_chunk)
        if out:
            yield out
    with use_compress():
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

    files_sent = sum(1 for e in entries if e.kind == "file")
    file_bytes_sent = sum(e.size for e in entries if e.kind == "file")
    headers = {"Content-Encoding": "zstd"} if codec.startswith("zstd") else {}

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
    cpu_us, _ = require_upload_headers(resp, "PUT /v1/contexts/tar")
    with timer.use("wait"):
        doc = resp.json()
    context_id = doc.get("context")
    if not isinstance(context_id, str) or len(context_id) != 64:
        raise WireError(f"invalid context id in tar response: {doc!r}", status=resp.status)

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
        files_skipped=0,
        file_bytes_skipped=0,
        files_hashed=0,
        total_wall_s=total_wall_s,
        total_cpu_s=total_cpu_s,
        phases=phases,
    )
