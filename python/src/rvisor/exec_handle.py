"""Unified background and streaming `ExecHandle` client (`#2894`)."""

from __future__ import annotations

from dataclasses import dataclass
from enum import Enum
import json
import time
import urllib.parse
from typing import TYPE_CHECKING, Any, Iterator, Mapping, Sequence, Union

from .errors import RvisorTimeoutError, TransportError
from .types import MAX_EXEC_TIMEOUT_MS, validate_job_id, validate_path_segment

if TYPE_CHECKING:
    from .client import Client
    from .transport import StreamHttpResponse

MAX_EXEC_BUFFER_BYTES = 16 * 1024 * 1024


def validate_exec_signal(signal: int) -> int:
    """Validate a POSIX signal number (`1..=64`)."""
    if isinstance(signal, bool) or not isinstance(signal, int) or not (1 <= signal <= 64):
        raise ValueError(f"signal must be an integer in 1..=64, got {signal!r}")
    return signal


class ExecStateKind(str, Enum):
    """Lifecycle state of a managed exec session."""

    RUNNING = "running"
    EXITED = "exited"
    FAILED = "failed"

    @property
    def is_terminal(self) -> bool:
        return self is not ExecStateKind.RUNNING

    @classmethod
    def from_wire(cls, raw: Any) -> ExecStateKind:
        if not isinstance(raw, str):
            raise TransportError(f"invalid exec state: expected str, got {type(raw).__name__}")
        try:
            return cls(raw)
        except ValueError as exc:
            raise TransportError(f"unknown exec state {raw!r}") from exc


class ExecStreamKind(str, Enum):
    """Output stream identifier for streaming exec events."""

    STDOUT = "stdout"
    STDERR = "stderr"

    @classmethod
    def from_wire(cls, raw: Any) -> ExecStreamKind:
        if not isinstance(raw, str):
            raise TransportError(
                f"invalid exec stream kind: expected str, got {type(raw).__name__}"
            )
        try:
            return cls(raw)
        except ValueError as exc:
            raise TransportError(f"unknown exec stream kind {raw!r}") from exc


@dataclass(frozen=True)
class ExecStarted:
    """Response returned by `POST /v1/sandboxes/{job_id}/exec/start`."""

    exec_id: str
    pid: int | None
    state: ExecStateKind

    @classmethod
    def from_dict(cls, data: Mapping[str, Any]) -> ExecStarted:
        return cls(
            exec_id=_req_non_empty_str(data, "exec_id", "ExecStarted"),
            pid=_opt_int(data, "pid", "ExecStarted"),
            state=ExecStateKind.from_wire(data.get("state")),
        )


@dataclass(frozen=True)
class ExecStatus:
    """Response returned by `GET /v1/sandboxes/{job_id}/exec/{exec_id}`."""

    exec_id: str
    state: ExecStateKind
    pid: int | None = None
    exit_code: int | None = None
    signal: int | None = None
    error_code: int | None = None
    error_message: str | None = None
    stdout_bytes: int = 0
    stderr_bytes: int = 0
    stdout_dropped_bytes: int = 0
    stderr_dropped_bytes: int = 0

    @property
    def is_done(self) -> bool:
        return self.state.is_terminal

    @classmethod
    def from_dict(cls, data: Mapping[str, Any]) -> ExecStatus:
        return cls(
            exec_id=_req_non_empty_str(data, "exec_id", "ExecStatus"),
            state=ExecStateKind.from_wire(data.get("state")),
            pid=_opt_int(data, "pid", "ExecStatus"),
            exit_code=_opt_int(data, "exit_code", "ExecStatus"),
            signal=_opt_int(data, "signal", "ExecStatus"),
            error_code=_opt_int(data, "error_code", "ExecStatus"),
            error_message=_opt_str(data, "error_message", "ExecStatus"),
            stdout_bytes=_req_int(data, "stdout_bytes", "ExecStatus"),
            stderr_bytes=_req_int(data, "stderr_bytes", "ExecStatus"),
            stdout_dropped_bytes=_req_int(data, "stdout_dropped_bytes", "ExecStatus"),
            stderr_dropped_bytes=_req_int(data, "stderr_dropped_bytes", "ExecStatus"),
        )


@dataclass(frozen=True)
class ExecOutput:
    """Response returned by `GET /v1/sandboxes/{job_id}/exec/{exec_id}/output`."""

    exec_id: str
    stdout: str
    stdout_offset: int
    stdout_next_offset: int
    stderr: str
    stderr_offset: int
    stderr_next_offset: int
    done: bool

    @classmethod
    def from_dict(cls, data: Mapping[str, Any]) -> ExecOutput:
        done = data.get("done")
        if not isinstance(done, bool):
            raise TransportError("missing `done` bool in ExecOutput")
        return cls(
            exec_id=_req_non_empty_str(data, "exec_id", "ExecOutput"),
            stdout=_req_str(data, "stdout", "ExecOutput"),
            stdout_offset=_req_int(data, "stdout_offset", "ExecOutput"),
            stdout_next_offset=_req_int(data, "stdout_next_offset", "ExecOutput"),
            stderr=_req_str(data, "stderr", "ExecOutput"),
            stderr_offset=_req_int(data, "stderr_offset", "ExecOutput"),
            stderr_next_offset=_req_int(data, "stderr_next_offset", "ExecOutput"),
            done=done,
        )


@dataclass(frozen=True)
class ExecKillResult:
    """Response returned by `POST /v1/sandboxes/{job_id}/exec/{exec_id}/kill`."""

    exec_id: str
    signaled: bool
    signal: int

    @classmethod
    def from_dict(cls, data: Mapping[str, Any]) -> ExecKillResult:
        signaled = data.get("signaled")
        if not isinstance(signaled, bool):
            raise TransportError("missing `signaled` bool in ExecKillResult")
        return cls(
            exec_id=_req_non_empty_str(data, "exec_id", "ExecKillResult"),
            signaled=signaled,
            signal=_req_int(data, "signal", "ExecKillResult"),
        )


@dataclass(frozen=True)
class ExecStreamChunk:
    """Output chunk event from `GET /v1/sandboxes/{job_id}/exec/{exec_id}/stream`."""

    exec_id: str
    stream: ExecStreamKind
    offset: int
    data: str
    type: str = "chunk"


@dataclass(frozen=True)
class ExecStreamTruncated:
    """Ring-buffer truncation marker event from `exec/{exec_id}/stream`."""

    exec_id: str
    stream: ExecStreamKind
    dropped_until: int
    type: str = "truncated"


@dataclass(frozen=True)
class ExecStreamDone:
    """Terminal lifecycle event from `exec/{exec_id}/stream`."""

    exec_id: str
    state: ExecStateKind
    exit_code: int | None = None
    signal: int | None = None
    error_code: int | None = None
    error_message: str | None = None
    type: str = "done"


ExecStreamEvent = Union[ExecStreamChunk, ExecStreamTruncated, ExecStreamDone]


def parse_exec_stream_event(data: Mapping[str, Any]) -> ExecStreamEvent:
    kind = _req_str(data, "type", "ExecStreamEvent")
    exec_id = _req_non_empty_str(data, "exec_id", "ExecStreamEvent")
    if kind == "chunk":
        return ExecStreamChunk(
            exec_id=exec_id,
            stream=ExecStreamKind.from_wire(data.get("stream")),
            offset=_req_int(data, "offset", "ExecStreamChunk"),
            data=_req_str(data, "data", "ExecStreamChunk"),
        )
    if kind == "truncated":
        return ExecStreamTruncated(
            exec_id=exec_id,
            stream=ExecStreamKind.from_wire(data.get("stream")),
            dropped_until=_req_int(data, "dropped_until", "ExecStreamTruncated"),
        )
    if kind == "done":
        return ExecStreamDone(
            exec_id=exec_id,
            state=ExecStateKind.from_wire(data.get("state")),
            exit_code=_opt_int(data, "exit_code", "ExecStreamDone"),
            signal=_opt_int(data, "signal", "ExecStreamDone"),
            error_code=_opt_int(data, "error_code", "ExecStreamDone"),
            error_message=_opt_str(data, "error_message", "ExecStreamDone"),
        )
    raise TransportError(f"unknown exec stream event type {kind!r}")


class ExecEventStream:
    """Closeable iterator and context manager yielding `ExecStreamEvent` items."""

    def __init__(self, stream: StreamHttpResponse) -> None:
        self._stream = stream
        self._lines: Iterator[str] = stream.iter_event_lines()

    def close(self) -> None:
        self._stream.close()

    def __enter__(self) -> ExecEventStream:
        return self

    def __exit__(self, exc_type: object, exc: object, tb: object) -> None:
        self.close()

    def __iter__(self) -> ExecEventStream:
        return self

    def __next__(self) -> ExecStreamEvent:
        line = next(self._lines)
        try:
            parsed = json.loads(line)
        except json.JSONDecodeError as exc:
            self.close()
            raise TransportError(f"invalid JSON in exec stream: {exc}") from exc
        if not isinstance(parsed, Mapping):
            self.close()
            raise TransportError("expected JSON object in exec stream")
        try:
            return parse_exec_stream_event(parsed)
        except Exception:
            self.close()
            raise


def build_exec_start_payload(
    command: Sequence[str],
    *,
    env: Mapping[str, str] | None = None,
    workdir: str | None = None,
    timeout_ms: int | None = None,
    stdin: str | None = None,
    detached: bool = False,
    stream: bool = False,
    max_output_buffer_bytes: int | None = None,
) -> dict[str, Any]:
    """Validate and construct the JSON body for `POST /v1/sandboxes/{job_id}/exec/start`."""
    if isinstance(command, (str, bytes)):
        raise TypeError("command must be a sequence of strings, not str/bytes")
    argv = list(command)
    if not argv or not isinstance(argv[0], str) or not argv[0]:
        raise ValueError("exec command must be a non-empty sequence of non-empty strings")
    for arg in argv:
        if not isinstance(arg, str):
            raise TypeError(f"exec command element must be str, got {type(arg).__name__}")
        if "\x00" in arg:
            raise ValueError("exec command argument must not contain NUL bytes")

    payload: dict[str, Any] = {"command": argv}

    if env is not None:
        env_map: dict[str, str] = {}
        for k, v in env.items():
            if not isinstance(k, str) or not isinstance(v, str):
                raise TypeError("exec env keys and values must be str")
            if not k or "=" in k or "\x00" in k:
                raise ValueError(f"invalid exec env key {k!r}")
            if "\x00" in v:
                raise ValueError(f"exec env value for {k!r} must not contain NUL bytes")
            env_map[k] = v
        if env_map:
            payload["env"] = env_map

    if workdir is not None:
        if not isinstance(workdir, str) or not workdir or "\x00" in workdir:
            raise ValueError("exec workdir must be a non-empty string without NUL bytes")
        payload["workdir"] = workdir

    if timeout_ms is not None:
        if (
            isinstance(timeout_ms, bool)
            or not isinstance(timeout_ms, int)
            or timeout_ms < 1
            or timeout_ms > MAX_EXEC_TIMEOUT_MS
        ):
            raise ValueError(
                f"timeout_ms must be an integer in 1..={MAX_EXEC_TIMEOUT_MS}, got {timeout_ms!r}"
            )
        payload["timeout_ms"] = timeout_ms

    if stdin is not None:
        if not isinstance(stdin, str):
            raise TypeError(f"stdin must be str, got {type(stdin).__name__}")
        payload["stdin"] = stdin

    if detached:
        payload["detached"] = True
    if stream:
        payload["stream"] = True

    if max_output_buffer_bytes is not None:
        if (
            isinstance(max_output_buffer_bytes, bool)
            or not isinstance(max_output_buffer_bytes, int)
            or max_output_buffer_bytes < 0
            or max_output_buffer_bytes > MAX_EXEC_BUFFER_BYTES
        ):
            raise ValueError(
                f"max_output_buffer_bytes must be in 0..={MAX_EXEC_BUFFER_BYTES}, "
                f"got {max_output_buffer_bytes!r}"
            )
        payload["max_output_buffer_bytes"] = max_output_buffer_bytes

    return payload


class ExecHandle:
    """Handle to a managed background or streaming exec session."""

    def __init__(
        self,
        client: Client,
        job_id: str,
        exec_id: str,
        *,
        pid: int | None = None,
        initial_state: ExecStateKind | None = None,
    ) -> None:
        self._client = client
        self._job_id = validate_job_id(job_id)
        self._exec_id = validate_path_segment(exec_id, "exec_id")
        self._pid = pid
        self._initial_state = initial_state

    @property
    def job_id(self) -> str:
        return self._job_id

    @property
    def exec_id(self) -> str:
        return self._exec_id

    @property
    def pid(self) -> int | None:
        return self._pid

    @property
    def initial_state(self) -> ExecStateKind | None:
        return self._initial_state

    def poll(self) -> ExecStatus:
        """`GET /v1/sandboxes/{job_id}/exec/{exec_id}`."""
        url = f"/v1/sandboxes/{self._job_id}/exec/{self._exec_id}"
        resp = self._client._request("GET", url, is_exec=True)
        parsed = self._client._try_parse_json(resp)
        if not isinstance(parsed, Mapping):
            raise TransportError("expected JSON object from GET /exec/{exec_id}")
        return ExecStatus.from_dict(parsed)

    def wait(
        self,
        *,
        poll_interval: float = 0.1,
        timeout: float | None = None,
    ) -> ExecStatus:
        """Poll until the exec session finishes (`exited` or `failed`), or `timeout` elapses."""
        interval = max(0.005, float(poll_interval))
        deadline = None if timeout is None else (time.monotonic() + float(timeout))
        while True:
            status = self.poll()
            if status.is_done:
                return status
            if deadline is not None:
                remaining = deadline - time.monotonic()
                if remaining <= 0.0:
                    raise RvisorTimeoutError(
                        f"exec {self._exec_id!r} on sandbox {self._job_id} did not finish within {timeout}s"
                    )
                time.sleep(min(interval, remaining))
            else:
                time.sleep(interval)

    def output(
        self,
        *,
        stdout_offset: int | None = None,
        stderr_offset: int | None = None,
        max_bytes: int | None = None,
    ) -> ExecOutput:
        """`GET /v1/sandboxes/{job_id}/exec/{exec_id}/output`."""
        params: list[tuple[str, str]] = []
        if stdout_offset is not None:
            params.append(("stdout_offset", str(_validate_u64(stdout_offset, "stdout_offset"))))
        if stderr_offset is not None:
            params.append(("stderr_offset", str(_validate_u64(stderr_offset, "stderr_offset"))))
        if max_bytes is not None:
            params.append(("max_bytes", str(_validate_u64(max_bytes, "max_bytes"))))
        qs = f"?{urllib.parse.urlencode(params)}" if params else ""
        url = f"/v1/sandboxes/{self._job_id}/exec/{self._exec_id}/output{qs}"
        resp = self._client._request("GET", url, is_exec=True)
        parsed = self._client._try_parse_json(resp)
        if not isinstance(parsed, Mapping):
            raise TransportError("expected JSON object from GET /exec/{exec_id}/output")
        return ExecOutput.from_dict(parsed)

    def kill(self, *, signal: int | None = None) -> ExecKillResult:
        """`POST /v1/sandboxes/{job_id}/exec/{exec_id}/kill`."""
        payload: dict[str, Any] = {}
        if signal is not None:
            payload["signal"] = validate_exec_signal(signal)
        url = f"/v1/sandboxes/{self._job_id}/exec/{self._exec_id}/kill"
        resp = self._client._request("POST", url, json_body=payload, is_exec=True)
        parsed = self._client._try_parse_json(resp)
        if not isinstance(parsed, Mapping):
            raise TransportError("expected JSON object from POST /exec/{exec_id}/kill")
        return ExecKillResult.from_dict(parsed)

    def stream(self) -> ExecEventStream:
        """`GET /v1/sandboxes/{job_id}/exec/{exec_id}/stream`."""
        url = f"/v1/sandboxes/{self._job_id}/exec/{self._exec_id}/stream"
        stream = self._client._open_stream(
            "GET",
            url,
            extra_headers={"Accept": "application/x-ndjson, text/event-stream"},
            is_exec=True,
        )
        return ExecEventStream(stream)


def _validate_u64(value: int, field: str) -> int:
    if isinstance(value, bool) or not isinstance(value, int) or value < 0 or value > 0xFFFF_FFFF_FFFF_FFFF:
        raise ValueError(f"{field} must be a non-negative 64-bit integer, got {value!r}")
    return value


def _req_str(data: Mapping[str, Any], key: str, ctx: str) -> str:
    val = data.get(key)
    if not isinstance(val, str):
        raise TransportError(f"missing string `{key}` in {ctx}")
    return val


def _req_non_empty_str(data: Mapping[str, Any], key: str, ctx: str) -> str:
    val = _req_str(data, key, ctx)
    if not val:
        raise TransportError(f"`{key}` in {ctx} must not be empty")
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


def _opt_int(data: Mapping[str, Any], key: str, ctx: str) -> int | None:
    val = data.get(key)
    if val is None:
        return None
    if isinstance(val, bool) or not isinstance(val, int):
        raise TransportError(f"invalid `{key}` in {ctx}: expected int")
    return val
