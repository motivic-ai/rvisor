"""Direct sandbox filesystem streaming CRUD and watch client (`#2893`)."""

from __future__ import annotations

from dataclasses import dataclass
from enum import Enum
import json
import urllib.parse
from typing import TYPE_CHECKING, Any, Iterator, Mapping

from .errors import TransportError
from .types import DeletedResponse, validate_job_id

if TYPE_CHECKING:
    from .client import Client
    from .transport import StreamHttpResponse

MAX_FS_PATH_BYTES = 4096


def validate_fs_path(path: str, field: str = "path") -> str:
    """Validate a non-empty guest filesystem path (`1..=4096` UTF-8 bytes, no NUL)."""
    if not isinstance(path, str):
        raise TypeError(f"{field} must be str, got {type(path).__name__}")
    if not path:
        raise ValueError(f"{field} must not be empty")
    raw = path.encode("utf-8")
    if len(raw) > MAX_FS_PATH_BYTES:
        raise ValueError(
            f"{field} exceeds maximum length of {MAX_FS_PATH_BYTES} bytes (got {len(raw)})"
        )
    if b"\x00" in raw:
        raise ValueError(f"{field} must not contain NUL bytes")
    return path


def _validate_mode(mode: int | None, field: str = "mode") -> int | None:
    if mode is None:
        return None
    if isinstance(mode, bool) or not isinstance(mode, int) or mode < 0 or mode > 0xFFFF_FFFF:
        raise ValueError(f"{field} must be an unsigned 32-bit integer, got {mode!r}")
    return mode


def _validate_u64(value: int | None, field: str) -> int | None:
    if value is None:
        return None
    if isinstance(value, bool) or not isinstance(value, int) or value < 0 or value > 0xFFFF_FFFF_FFFF_FFFF:
        raise ValueError(f"{field} must be a non-negative 64-bit integer, got {value!r}")
    return value


def _encode_query(params: list[tuple[str, str]]) -> str:
    return urllib.parse.urlencode(params, quote_via=urllib.parse.quote)


class FsFileKind(str, Enum):
    """Guest filesystem object kind."""

    REGULAR = "regular"
    DIRECTORY = "directory"
    SYMLINK = "symlink"
    FIFO = "fifo"
    CHAR_DEV = "char_dev"
    BLOCK_DEV = "block_dev"
    SOCKET = "socket"
    OTHER = "other"

    @classmethod
    def from_wire(cls, raw: Any) -> FsFileKind:
        if not isinstance(raw, str):
            raise TransportError(f"invalid fs file kind: expected str, got {type(raw).__name__}")
        try:
            return cls(raw)
        except ValueError as exc:
            raise TransportError(f"unknown fs file kind {raw!r}") from exc


@dataclass(frozen=True)
class FsStat:
    """Metadata returned by `GET /v1/sandboxes/{job_id}/fs/stat`."""

    kind: FsFileKind
    size: int
    mode: int
    uid: int
    gid: int
    nlink: int
    ino: int
    atime_ns: int
    mtime_ns: int
    ctime_ns: int
    symlink_target: str | None = None

    @classmethod
    def from_dict(cls, data: Mapping[str, Any]) -> FsStat:
        return cls(
            kind=FsFileKind.from_wire(data.get("kind")),
            size=_req_int(data, "size", "FsStat"),
            mode=_req_int(data, "mode", "FsStat"),
            uid=_req_int(data, "uid", "FsStat"),
            gid=_req_int(data, "gid", "FsStat"),
            nlink=_req_int(data, "nlink", "FsStat"),
            ino=_req_int(data, "ino", "FsStat"),
            atime_ns=_req_int(data, "atime_ns", "FsStat"),
            mtime_ns=_req_int(data, "mtime_ns", "FsStat"),
            ctime_ns=_req_int(data, "ctime_ns", "FsStat"),
            symlink_target=_opt_str(data, "symlink_target", "FsStat"),
        )


@dataclass(frozen=True)
class FsDirEntry:
    """One directory entry inside `FsLsResponse`."""

    name: str
    kind: FsFileKind
    ino: int
    size: int
    mode: int
    mtime_ns: int

    @classmethod
    def from_dict(cls, data: Mapping[str, Any]) -> FsDirEntry:
        return cls(
            name=_req_str(data, "name", "FsDirEntry"),
            kind=FsFileKind.from_wire(data.get("kind")),
            ino=_req_int(data, "ino", "FsDirEntry"),
            size=_req_int(data, "size", "FsDirEntry"),
            mode=_req_int(data, "mode", "FsDirEntry"),
            mtime_ns=_req_int(data, "mtime_ns", "FsDirEntry"),
        )


@dataclass(frozen=True)
class FsLsResponse:
    """Directory listing returned by `GET /v1/sandboxes/{job_id}/fs/ls`."""

    path: str
    entries: tuple[FsDirEntry, ...]

    @classmethod
    def from_dict(cls, data: Mapping[str, Any]) -> FsLsResponse:
        raw_entries = data.get("entries")
        if not isinstance(raw_entries, list):
            raise TransportError("missing `entries` list in FsLsResponse")
        entries: list[FsDirEntry] = []
        for item in raw_entries:
            if not isinstance(item, Mapping):
                raise TransportError("invalid entry in FsLsResponse.entries")
            entries.append(FsDirEntry.from_dict(item))
        return cls(
            path=_req_str(data, "path", "FsLsResponse"),
            entries=tuple(entries),
        )


@dataclass(frozen=True)
class FsOpResponse:
    """Response returned by `mkdir`, `mv`, and `write` filesystem endpoints."""

    ok: bool
    path: str

    @classmethod
    def from_dict(cls, data: Mapping[str, Any]) -> FsOpResponse:
        ok = data.get("ok")
        if not isinstance(ok, bool):
            raise TransportError("missing `ok` bool in FsOpResponse")
        return cls(ok=ok, path=_req_str(data, "path", "FsOpResponse"))


class FsWatchEventKind(str, Enum):
    """Filesystem watch event kind."""

    CREATED = "created"
    MODIFIED = "modified"
    DELETED = "deleted"
    RENAMED = "renamed"
    ATTR_CHANGED = "attr_changed"
    OVERFLOW = "overflow"

    @classmethod
    def from_wire(cls, raw: Any) -> FsWatchEventKind:
        if not isinstance(raw, str):
            raise TransportError(
                f"invalid fs watch event kind: expected str, got {type(raw).__name__}"
            )
        try:
            return cls(raw)
        except ValueError as exc:
            raise TransportError(f"unknown fs watch event kind {raw!r}") from exc


@dataclass(frozen=True)
class FsWatchEvent:
    """One event yielded by `GET /v1/sandboxes/{job_id}/fs/watch`."""

    watch_id: int
    seq: int
    kind: FsWatchEventKind
    path: str
    old_path: str | None = None
    is_dir: bool = False

    @classmethod
    def from_dict(cls, data: Mapping[str, Any]) -> FsWatchEvent:
        is_dir = data.get("is_dir")
        if not isinstance(is_dir, bool):
            raise TransportError("missing `is_dir` bool in FsWatchEvent")
        return cls(
            watch_id=_req_int(data, "watch_id", "FsWatchEvent"),
            seq=_req_int(data, "seq", "FsWatchEvent"),
            kind=FsWatchEventKind.from_wire(data.get("kind")),
            path=_req_str(data, "path", "FsWatchEvent"),
            old_path=_opt_str(data, "old_path", "FsWatchEvent"),
            is_dir=is_dir,
        )


class FsWatchStream:
    """Closeable iterator and context manager yielding `FsWatchEvent` items."""

    def __init__(self, stream: StreamHttpResponse) -> None:
        self._stream = stream
        self._lines: Iterator[str] = stream.iter_event_lines()

    def close(self) -> None:
        self._stream.close()

    def __enter__(self) -> FsWatchStream:
        return self

    def __exit__(self, exc_type: object, exc: object, tb: object) -> None:
        self.close()

    def __iter__(self) -> FsWatchStream:
        return self

    def __next__(self) -> FsWatchEvent:
        line = next(self._lines)
        try:
            parsed = json.loads(line)
        except json.JSONDecodeError as exc:
            self.close()
            raise TransportError(f"invalid JSON in fs watch stream: {exc}") from exc
        if not isinstance(parsed, Mapping):
            self.close()
            raise TransportError("expected JSON object in fs watch stream")
        try:
            return FsWatchEvent.from_dict(parsed)
        except Exception:
            self.close()
            raise


class SandboxFs:
    """Direct sandbox filesystem CRUD, streaming I/O, and watch handle."""

    def __init__(self, client: Client, job_id: str) -> None:
        self._client = client
        self._job_id = validate_job_id(job_id)

    @property
    def job_id(self) -> str:
        return self._job_id

    def stat(
        self,
        path: str,
        *,
        follow_symlinks: bool = False,
        as_root: bool = False,
    ) -> FsStat:
        """`GET /v1/sandboxes/{job_id}/fs/stat`."""
        valid = validate_fs_path(path, "path")
        params: list[tuple[str, str]] = [("path", valid)]
        if follow_symlinks:
            params.append(("follow_symlinks", "true"))
        if as_root:
            params.append(("as_root", "true"))
        url = f"/v1/sandboxes/{self._job_id}/fs/stat?{_encode_query(params)}"
        resp = self._client._request("GET", url)
        parsed = self._client._try_parse_json(resp)
        if not isinstance(parsed, Mapping):
            raise TransportError("expected JSON object from GET /fs/stat")
        return FsStat.from_dict(parsed)

    def ls(self, path: str = "/", *, as_root: bool = False) -> FsLsResponse:
        """`GET /v1/sandboxes/{job_id}/fs/ls`."""
        valid = validate_fs_path(path, "path")
        params: list[tuple[str, str]] = [("path", valid)]
        if as_root:
            params.append(("as_root", "true"))
        url = f"/v1/sandboxes/{self._job_id}/fs/ls?{_encode_query(params)}"
        resp = self._client._request("GET", url)
        parsed = self._client._try_parse_json(resp)
        if not isinstance(parsed, Mapping):
            raise TransportError("expected JSON object from GET /fs/ls")
        return FsLsResponse.from_dict(parsed)

    def mkdir(
        self,
        path: str,
        *,
        mode: int | None = None,
        parents: bool = False,
        as_root: bool = False,
    ) -> FsOpResponse:
        """`POST /v1/sandboxes/{job_id}/fs/mkdir`."""
        valid = validate_fs_path(path, "path")
        valid_mode = _validate_mode(mode, "mode")
        payload: dict[str, Any] = {"path": valid}
        if valid_mode is not None:
            payload["mode"] = valid_mode
        if parents:
            payload["parents"] = True
        if as_root:
            payload["as_root"] = True
        url = f"/v1/sandboxes/{self._job_id}/fs/mkdir"
        resp = self._client._request("POST", url, json_body=payload)
        parsed = self._client._try_parse_json(resp)
        if not isinstance(parsed, Mapping):
            raise TransportError("expected JSON object from POST /fs/mkdir")
        return FsOpResponse.from_dict(parsed)

    def rm(
        self,
        path: str,
        *,
        recursive: bool = False,
        force: bool = False,
        as_root: bool = False,
    ) -> DeletedResponse:
        """`DELETE /v1/sandboxes/{job_id}/fs`."""
        valid = validate_fs_path(path, "path")
        params: list[tuple[str, str]] = [("path", valid)]
        if recursive:
            params.append(("recursive", "true"))
        if force:
            params.append(("force", "true"))
        if as_root:
            params.append(("as_root", "true"))
        url = f"/v1/sandboxes/{self._job_id}/fs?{_encode_query(params)}"
        resp = self._client._request("DELETE", url)
        parsed = self._client._try_parse_json(resp)
        if not isinstance(parsed, Mapping):
            raise TransportError("expected JSON object from DELETE /fs")
        return DeletedResponse.from_dict(parsed)

    def mv(
        self,
        src: str,
        dst: str,
        *,
        replace: bool = False,
        as_root: bool = False,
    ) -> FsOpResponse:
        """`POST /v1/sandboxes/{job_id}/fs/mv`."""
        valid_src = validate_fs_path(src, "src")
        valid_dst = validate_fs_path(dst, "dst")
        payload: dict[str, Any] = {"src": valid_src, "dst": valid_dst}
        if replace:
            payload["replace"] = True
        if as_root:
            payload["as_root"] = True
        url = f"/v1/sandboxes/{self._job_id}/fs/mv"
        resp = self._client._request("POST", url, json_body=payload)
        parsed = self._client._try_parse_json(resp)
        if not isinstance(parsed, Mapping):
            raise TransportError("expected JSON object from POST /fs/mv")
        return FsOpResponse.from_dict(parsed)

    def read_bytes(
        self,
        path: str,
        *,
        offset: int | None = None,
        max_bytes: int | None = None,
        as_root: bool = False,
    ) -> bytes:
        """`GET /v1/sandboxes/{job_id}/fs/file` returning raw `application/octet-stream` bytes."""
        valid = validate_fs_path(path, "path")
        valid_offset = _validate_u64(offset, "offset")
        valid_max = _validate_u64(max_bytes, "max_bytes")
        params: list[tuple[str, str]] = [("path", valid)]
        if valid_offset is not None:
            params.append(("offset", str(valid_offset)))
        if valid_max is not None:
            params.append(("max_bytes", str(valid_max)))
        if as_root:
            params.append(("as_root", "true"))
        url = f"/v1/sandboxes/{self._job_id}/fs/file?{_encode_query(params)}"
        resp = self._client._request(
            "GET",
            url,
            extra_headers={"Accept": "application/octet-stream"},
        )
        return resp.body

    def read_text(
        self,
        path: str,
        *,
        offset: int | None = None,
        max_bytes: int | None = None,
        as_root: bool = False,
        encoding: str = "utf-8",
    ) -> str:
        """Read a guest file as decoded text."""
        data = self.read_bytes(
            path,
            offset=offset,
            max_bytes=max_bytes,
            as_root=as_root,
        )
        try:
            return data.decode(encoding)
        except UnicodeDecodeError as exc:
            raise TransportError(f"file {path!r} is not valid {encoding}: {exc}") from exc

    def write_bytes(
        self,
        path: str,
        data: bytes | bytearray | memoryview,
        *,
        atomic: bool = True,
        mode: int | None = None,
        create_parents: bool = False,
        as_root: bool = False,
    ) -> FsOpResponse:
        """`PUT /v1/sandboxes/{job_id}/fs/file` with raw `application/octet-stream` bytes."""
        valid = validate_fs_path(path, "path")
        if not isinstance(data, (bytes, bytearray, memoryview)):
            raise TypeError(f"data must be bytes-like, got {type(data).__name__}")
        raw_bytes = bytes(data)
        valid_mode = _validate_mode(mode, "mode")
        params: list[tuple[str, str]] = [
            ("path", valid),
            ("atomic", "true" if atomic else "false"),
        ]
        if valid_mode is not None:
            params.append(("mode", str(valid_mode)))
        if create_parents:
            params.append(("create_parents", "true"))
        if as_root:
            params.append(("as_root", "true"))
        url = f"/v1/sandboxes/{self._job_id}/fs/file?{_encode_query(params)}"
        resp = self._client._request_raw(
            "PUT",
            url,
            body=raw_bytes,
            extra_headers={"Content-Type": "application/octet-stream"},
        )
        parsed = self._client._try_parse_json(resp)
        if not isinstance(parsed, Mapping):
            raise TransportError("expected JSON object from PUT /fs/file")
        return FsOpResponse.from_dict(parsed)

    def write_text(
        self,
        path: str,
        text: str,
        *,
        atomic: bool = True,
        mode: int | None = None,
        create_parents: bool = False,
        as_root: bool = False,
        encoding: str = "utf-8",
    ) -> FsOpResponse:
        """Write UTF-8 text to a guest file (`atomic=True` by default)."""
        if not isinstance(text, str):
            raise TypeError(f"text must be str, got {type(text).__name__}")
        return self.write_bytes(
            path,
            text.encode(encoding),
            atomic=atomic,
            mode=mode,
            create_parents=create_parents,
            as_root=as_root,
        )

    def watch(
        self,
        path: str,
        *,
        recursive: bool = False,
        as_root: bool = False,
    ) -> FsWatchStream:
        """`GET /v1/sandboxes/{job_id}/fs/watch` returning a closeable `FsWatchStream`."""
        valid = validate_fs_path(path, "path")
        params: list[tuple[str, str]] = [("path", valid)]
        if recursive:
            params.append(("recursive", "true"))
        if as_root:
            params.append(("as_root", "true"))
        url = f"/v1/sandboxes/{self._job_id}/fs/watch?{_encode_query(params)}"
        stream = self._client._open_stream(
            "GET",
            url,
            extra_headers={"Accept": "application/x-ndjson, text/event-stream"},
        )
        return FsWatchStream(stream)


def _req_str(data: Mapping[str, Any], key: str, ctx: str) -> str:
    val = data.get(key)
    if not isinstance(val, str):
        raise TransportError(f"missing string `{key}` in {ctx}")
    return val


def _opt_str(data: Mapping[str, Any], key: str, ctx: str) -> str | None:
    val = data.get(key)
    if val is None:
        return None
    if not isinstance(val, str):
        raise TransportError(f"invalid `{key}` in {ctx}: expected str")
    return val


def _req_int(data: Mapping[str, Any], key: str, ctx: str) -> int:
    val = data.get(key)
    if isinstance(val, bool) or not isinstance(val, int):
        raise TransportError(f"missing int `{key}` in {ctx}")
    return val
