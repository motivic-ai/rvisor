"""MCP tool definitions and handlers backed by the rvisor Python SDK."""

from __future__ import annotations

import base64
import binascii
from dataclasses import dataclass
import inspect
import json
import posixpath
from typing import Any, Callable, Mapping
import urllib.parse

from ..client import Client, generate_request_id
from ..desktop import DesktopSandbox
from ..errors import ApiError, RvisorError
from ..fs import SandboxFs
from ..sdk import Sandbox
from ..types import (
    SandboxInfo,
    Snapshot,
    SnapshotMode,
    validate_job_id,
    validate_path_segment,
    validate_snapshot_id,
)
from .protocol import (
    INVALID_PARAMS,
    JsonRpcError,
    image_content,
    text_content,
    tool_error,
    tool_result,
)

DEFAULT_FS_READ_BYTES = 256 * 1024  # 256 KiB
MAX_FS_READ_BYTES = 4 * 1024 * 1024  # 4 MiB
DEFAULT_EXEC_OUTPUT_BYTES = 256 * 1024  # 256 KiB
MAX_CLONE_COUNT = 64
MAX_RECURSIVE_LS_ENTRIES = 2000
MAX_RECURSIVE_LS_DEPTH = 32


@dataclass(frozen=True)
class McpConfig:
    """Configuration for `RvisorMcpServer`."""

    api_url: str | None = None
    api_key: str | None = None
    api_key_file: str | None = None
    auth_token: str | None = None
    default_image: str | None = None
    max_read_bytes: int = DEFAULT_FS_READ_BYTES
    max_exec_output_bytes: int = DEFAULT_EXEC_OUTPUT_BYTES
    timeout: float = 30.0

    def __post_init__(self) -> None:
        if (
            isinstance(self.max_read_bytes, bool)
            or not isinstance(self.max_read_bytes, int)
            or not (1 <= self.max_read_bytes <= MAX_FS_READ_BYTES)
        ):
            raise ValueError(
                f"max_read_bytes must be an integer in 1..={MAX_FS_READ_BYTES}, got {self.max_read_bytes!r}"
            )
        if (
            isinstance(self.max_exec_output_bytes, bool)
            or not isinstance(self.max_exec_output_bytes, int)
            or self.max_exec_output_bytes < 1
        ):
            raise ValueError(
                f"max_exec_output_bytes must be a positive integer, got {self.max_exec_output_bytes!r}"
            )

    def secret_values(self) -> tuple[str, ...]:
        secrets_list: list[str] = []
        if self.api_key:
            secrets_list.append(self.api_key)
        if self.auth_token:
            secrets_list.append(self.auth_token)
        return tuple(secrets_list)


ToolHandler = Callable[[Client, McpConfig, dict[str, Any]], dict[str, Any]]


@dataclass(frozen=True)
class ToolSpec:
    """Declarative MCP tool specification and execution handler."""

    name: str
    description: str
    input_schema: dict[str, Any]
    handler: ToolHandler

    def to_mcp_dict(self) -> dict[str, Any]:
        return {
            "name": self.name,
            "description": self.description,
            "inputSchema": self.input_schema,
        }


# ---------------------------------------------------------------------------
# Internal helpers
# ---------------------------------------------------------------------------


def _sandbox_info_dict(info: SandboxInfo) -> dict[str, Any]:
    out: dict[str, Any] = {
        "sandbox_id": info.job_id,
        "state": info.state,
    }
    if info.runtime is not None:
        out["runtime"] = info.runtime.value
    if info.tier is not None:
        out["tier"] = info.tier.value
    if info.image is not None:
        out["image"] = info.image
    if info.region is not None:
        out["region"] = info.region
    if info.placed_region is not None:
        out["placed_region"] = info.placed_region
    if info.worker_id is not None:
        out["worker_id"] = info.worker_id
    if info.last_snapshot is not None:
        out["last_snapshot"] = info.last_snapshot
    if info.exit is not None:
        reason = info.exit.reason
        out["exit"] = {
            "reason": reason.value if hasattr(reason, "value") else str(reason),
            "exit_code": info.exit.exit_code,
            "exited_at_unix_ms": info.exit.exited_at_unix_ms,
            "exit_count": info.exit.exit_count,
        }
    return out


def _attach_sandbox(client: Client, sandbox_id: str) -> Sandbox:
    jid = validate_job_id(sandbox_id)
    return Sandbox(client=client, _info=SandboxInfo(job_id=jid, state="running"), _track=False)


def _normalize_command(command: Any) -> list[str]:
    if isinstance(command, str):
        if not command.strip():
            raise JsonRpcError(INVALID_PARAMS, "argument 'command' string must not be empty")
        return ["sh", "-c", command]
    if isinstance(command, list):
        if not command or not all(isinstance(part, str) for part in command):
            raise JsonRpcError(
                INVALID_PARAMS,
                "argument 'command' array must be a non-empty list of strings",
            )
        if not command[0]:
            raise JsonRpcError(INVALID_PARAMS, "argument 'command[0]' must not be empty")
        return list(command)
    raise JsonRpcError(INVALID_PARAMS, "argument 'command' must be a string or list of strings")


def _secs_to_timeout_ms(timeout_secs: Any) -> int | None:
    if timeout_secs is None:
        return None
    ms = max(1, round(float(timeout_secs) * 1000.0))
    return ms


def _truncate_utf8(text: str, max_bytes: int) -> tuple[str, bool]:
    raw = text.encode("utf-8")
    if len(raw) <= max_bytes:
        return text, False
    truncated_bytes = raw[:max_bytes]
    return truncated_bytes.decode("utf-8", errors="ignore"), True


def _callable_accepts_kwarg(fn: Any, kwarg: str) -> bool:
    try:
        sig = inspect.signature(fn)
    except (TypeError, ValueError):
        return False
    for param in sig.parameters.values():
        if param.kind == inspect.Parameter.VAR_KEYWORD:
            return True
        if param.name == kwarg:
            return True
    return False


def _serialize_any(obj: Any) -> Any:
    if isinstance(obj, Mapping):
        return dict(obj)
    if hasattr(obj, "to_dict") and callable(obj.to_dict):
        return obj.to_dict()
    if hasattr(obj, "__dict__"):
        return {k: v for k, v in obj.__dict__.items() if not k.startswith("_")}
    return obj


# ---------------------------------------------------------------------------
# Sandbox lifecycle handlers
# ---------------------------------------------------------------------------


def _handle_sandbox_create(client: Client, config: McpConfig, args: dict[str, Any]) -> dict[str, Any]:
    image = args.get("image") or config.default_image
    desktop = bool(args.get("desktop", False))
    cpu_millis = args.get("cpu_millis")
    memory_mib = args.get("memory_mib")
    env = args.get("env")
    runtime = args.get("runtime")
    regions = args.get("regions")
    meshes = args.get("meshes")

    vcpus = (cpu_millis / 1000.0) if cpu_millis is not None else None

    if desktop:
        dsb = DesktopSandbox.create(
            image=image,
            runtime=runtime or "vivid",
            vcpus=vcpus,
            ram_mib=memory_mib,
            env=env,
            region=regions[0] if regions else None,
            client=client,
        )
        payload: dict[str, Any] = {
            "sandbox_id": dsb.id,
            "state": dsb.sandbox.state,
            "runtime": dsb.sandbox.runtime.value if dsb.sandbox.runtime else (runtime or "vivid"),
            "desktop": True,
            "display": dsb.display,
            "vnc_url": dsb.vnc_url,
            "cdp_url": dsb.cdp_url,
        }
        if dsb.ready_info is not None:
            payload["geometry"] = {
                "width": dsb.ready_info.width,
                "height": dsb.ready_info.height,
            }
        return tool_result(payload)

    if not image:
        raise JsonRpcError(
            INVALID_PARAMS,
            "missing required argument: image (or configure --default-image)",
        )

    if meshes is not None and not _callable_accepts_kwarg(Sandbox.create, "meshes"):
        body: dict[str, Any] = {"image": image, "tier": "on-demand", "wait": True}
        if runtime is not None:
            body["runtime"] = runtime
        if vcpus is not None:
            body["vcpus"] = vcpus
        if memory_mib is not None:
            body["ram_mib"] = memory_mib
        if env is not None:
            body["env"] = env
        if regions is not None:
            body["regions"] = regions
        body["meshes"] = list(meshes)
        resp = client._request(
            "POST",
            "/v1/sandboxes",
            json_body=body,
            extra_headers={"Idempotency-Key": generate_request_id()},
            idempotent=True,
        )
        info = client._parse_sandbox_response(resp)
        return tool_result(_sandbox_info_dict(info))

    create_kwargs: dict[str, Any] = {
        "image": image,
        "runtime": runtime,
        "vcpus": vcpus,
        "ram_mib": memory_mib,
        "env": env,
        "regions": regions,
        "wait": True,
        "client": client,
    }
    if meshes is not None:
        create_kwargs["meshes"] = meshes
    sb = Sandbox.create(**create_kwargs)
    return tool_result(_sandbox_info_dict(sb.info))


def _handle_sandbox_list(client: Client, _config: McpConfig, args: dict[str, Any]) -> dict[str, Any]:
    listing = client.list_sandboxes(
        state=args.get("state"),
        limit=args.get("limit"),
        cursor=args.get("cursor"),
    )
    items = [_sandbox_info_dict(sb) for sb in listing.sandboxes]
    return tool_result(
        {
            "sandboxes": items,
            "count": len(items),
            "next_cursor": listing.next_cursor,
        }
    )


def _handle_sandbox_get(client: Client, _config: McpConfig, args: dict[str, Any]) -> dict[str, Any]:
    info = client.get_sandbox(args["sandbox_id"])
    return tool_result(_sandbox_info_dict(info))


def _handle_sandbox_terminate(client: Client, _config: McpConfig, args: dict[str, Any]) -> dict[str, Any]:
    resp = client.terminate_sandbox(
        args["sandbox_id"],
        grace=args.get("grace_secs"),
    )
    return tool_result(
        {
            "sandbox_id": resp.job_id,
            "status": resp.status.value,
        }
    )


# ---------------------------------------------------------------------------
# Direct filesystem handlers (`sb.fs.*`)
# ---------------------------------------------------------------------------


def _handle_fs_stat(client: Client, _config: McpConfig, args: dict[str, Any]) -> dict[str, Any]:
    fs = SandboxFs(client, args["sandbox_id"])
    st = fs.stat(args["path"])
    return tool_result(
        {
            "path": args["path"],
            "kind": st.kind.value,
            "size": st.size,
            "mode": st.mode,
            "uid": st.uid,
            "gid": st.gid,
            "nlink": st.nlink,
            "ino": st.ino,
            "atime_ns": st.atime_ns,
            "mtime_ns": st.mtime_ns,
            "ctime_ns": st.ctime_ns,
            "symlink_target": st.symlink_target,
        }
    )


def _handle_fs_ls(client: Client, _config: McpConfig, args: dict[str, Any]) -> dict[str, Any]:
    fs = SandboxFs(client, args["sandbox_id"])
    root_path = args.get("path", "/")
    recursive = bool(args.get("recursive", False))

    if not recursive:
        listing = fs.ls(root_path)
        return tool_result(
            {
                "path": listing.path,
                "entries": [
                    {
                        "name": e.name,
                        "kind": e.kind.value,
                        "size": e.size,
                        "mode": e.mode,
                        "ino": e.ino,
                        "mtime_ns": e.mtime_ns,
                    }
                    for e in listing.entries
                ],
                "truncated": False,
            }
        )

    entries_out: list[dict[str, Any]] = []
    truncated = False
    visited: set[tuple[int, str]] = set()
    stack: list[tuple[str, int]] = [(root_path, 0)]

    while stack:
        cur_path, depth = stack.pop()
        if depth > MAX_RECURSIVE_LS_DEPTH:
            truncated = True
            continue
        listing = fs.ls(cur_path)
        subdirs: list[tuple[str, int]] = []
        for entry in listing.entries:
            full_path = posixpath.join(listing.path, entry.name)
            entries_out.append(
                {
                    "name": entry.name,
                    "path": full_path,
                    "kind": entry.kind.value,
                    "size": entry.size,
                    "mode": entry.mode,
                    "ino": entry.ino,
                    "mtime_ns": entry.mtime_ns,
                }
            )
            if len(entries_out) >= MAX_RECURSIVE_LS_ENTRIES:
                truncated = True
                break
            if entry.kind.value == "directory":
                key = (entry.ino, full_path)
                if key not in visited:
                    visited.add(key)
                    subdirs.append((full_path, depth + 1))
        if truncated:
            break
        for sub in reversed(subdirs):
            stack.append(sub)

    return tool_result(
        {
            "path": root_path,
            "recursive": True,
            "entries": entries_out,
            "truncated": truncated,
        }
    )


def _handle_fs_read(client: Client, config: McpConfig, args: dict[str, Any]) -> dict[str, Any]:
    fs = SandboxFs(client, args["sandbox_id"])
    path = args["path"]
    encoding = args.get("encoding", "utf-8")
    requested_max = args.get("max_bytes")
    cap = config.max_read_bytes if requested_max is None else min(int(requested_max), MAX_FS_READ_BYTES)

    raw = fs.read_bytes(path, max_bytes=cap + 1)
    truncated = len(raw) > cap
    if truncated:
        raw = raw[:cap]

    if encoding == "base64":
        content = base64.b64encode(raw).decode("ascii")
    else:
        try:
            content = raw.decode("utf-8")
        except UnicodeDecodeError as exc:
            return tool_error(
                f"file {path!r} is not valid UTF-8 ({exc}); retry with encoding='base64'",
                code="invalid_utf8",
            )

    return tool_result(
        {
            "path": path,
            "encoding": encoding,
            "size": len(raw),
            "truncated": truncated,
            "content": content,
        }
    )


def _handle_fs_write(client: Client, _config: McpConfig, args: dict[str, Any]) -> dict[str, Any]:
    fs = SandboxFs(client, args["sandbox_id"])
    path = args["path"]
    encoding = args.get("encoding", "utf-8")
    atomic = bool(args.get("atomic", True))
    mode = args.get("mode")
    raw_content = args["content"]

    if encoding == "base64":
        try:
            data = base64.b64decode(raw_content, validate=True)
        except (binascii.Error, ValueError) as exc:
            raise JsonRpcError(INVALID_PARAMS, f"invalid base64 content: {exc}") from exc
    else:
        data = raw_content.encode("utf-8")

    resp = fs.write_bytes(path, data, atomic=atomic, mode=mode)
    return tool_result(
        {
            "ok": resp.ok,
            "path": resp.path,
            "bytes_written": len(data),
        }
    )


def _handle_fs_mkdir(client: Client, _config: McpConfig, args: dict[str, Any]) -> dict[str, Any]:
    fs = SandboxFs(client, args["sandbox_id"])
    resp = fs.mkdir(
        args["path"],
        parents=bool(args.get("parents", True)),
        mode=args.get("mode"),
    )
    return tool_result({"ok": resp.ok, "path": resp.path})


def _handle_fs_rm(client: Client, _config: McpConfig, args: dict[str, Any]) -> dict[str, Any]:
    fs = SandboxFs(client, args["sandbox_id"])
    resp = fs.rm(args["path"], recursive=bool(args.get("recursive", False)))
    return tool_result({"deleted": resp.deleted, "path": args["path"]})


def _handle_fs_mv(client: Client, _config: McpConfig, args: dict[str, Any]) -> dict[str, Any]:
    fs = SandboxFs(client, args["sandbox_id"])
    resp = fs.mv(args["src"], args["dst"])
    return tool_result(
        {
            "ok": resp.ok,
            "path": resp.path,
            "src": args["src"],
            "dst": args["dst"],
        }
    )


# ---------------------------------------------------------------------------
# Exec handlers (`ExecHandle` & sync exec)
# ---------------------------------------------------------------------------


def _handle_exec_run(client: Client, config: McpConfig, args: dict[str, Any]) -> dict[str, Any]:
    argv = _normalize_command(args["command"])
    timeout_ms = _secs_to_timeout_ms(args.get("timeout_secs"))
    res = client.exec_sandbox(
        args["sandbox_id"],
        argv,
        env=args.get("env"),
        workdir=args.get("cwd"),
        timeout_ms=timeout_ms,
    )
    stdout, stdout_trunc = _truncate_utf8(res.stdout, config.max_exec_output_bytes)
    stderr, stderr_trunc = _truncate_utf8(res.stderr, config.max_exec_output_bytes)
    return tool_result(
        {
            "exit_code": res.exit_code,
            "ok": res.ok,
            "stdout": stdout,
            "stderr": stderr,
            "truncated": stdout_trunc or stderr_trunc,
            "stdout_truncated": stdout_trunc,
            "stderr_truncated": stderr_trunc,
        }
    )


def _handle_exec_start(client: Client, _config: McpConfig, args: dict[str, Any]) -> dict[str, Any]:
    argv = _normalize_command(args["command"])
    timeout_ms = _secs_to_timeout_ms(args.get("timeout_secs"))
    handle = client.exec_start(
        args["sandbox_id"],
        argv,
        env=args.get("env"),
        workdir=args.get("cwd"),
        timeout_ms=timeout_ms,
        detached=True,
    )
    return tool_result(
        {
            "sandbox_id": handle.job_id,
            "exec_id": handle.exec_id,
            "pid": handle.pid,
            "status": handle.initial_state.value if handle.initial_state is not None else "running",
        }
    )


def _handle_exec_status(client: Client, _config: McpConfig, args: dict[str, Any]) -> dict[str, Any]:
    status = client.exec_handle(args["sandbox_id"], args["exec_id"]).poll()
    return tool_result(
        {
            "exec_id": status.exec_id,
            "state": status.state.value,
            "is_done": status.is_done,
            "pid": status.pid,
            "exit_code": status.exit_code,
            "signal": status.signal,
            "error_code": status.error_code,
            "error_message": status.error_message,
            "stdout_bytes": status.stdout_bytes,
            "stderr_bytes": status.stderr_bytes,
            "stdout_dropped_bytes": status.stdout_dropped_bytes,
            "stderr_dropped_bytes": status.stderr_dropped_bytes,
        }
    )


def _handle_exec_output(client: Client, config: McpConfig, args: dict[str, Any]) -> dict[str, Any]:
    max_bytes = args.get("max_bytes")
    if max_bytes is not None:
        max_bytes = min(int(max_bytes), MAX_FS_READ_BYTES)
    else:
        max_bytes = config.max_exec_output_bytes
    out = client.exec_handle(args["sandbox_id"], args["exec_id"]).output(
        stdout_offset=args.get("stdout_offset"),
        stderr_offset=args.get("stderr_offset"),
        max_bytes=max_bytes,
    )
    return tool_result(
        {
            "exec_id": out.exec_id,
            "stdout": out.stdout,
            "stdout_offset": out.stdout_offset,
            "stdout_next_offset": out.stdout_next_offset,
            "stderr": out.stderr,
            "stderr_offset": out.stderr_offset,
            "stderr_next_offset": out.stderr_next_offset,
            "done": out.done,
        }
    )


def _handle_exec_stdin(client: Client, _config: McpConfig, args: dict[str, Any]) -> dict[str, Any]:
    jid = validate_job_id(args["sandbox_id"])
    eid = validate_path_segment(args["exec_id"], "exec_id")
    data = args.get("data")
    eof = args.get("eof")
    if data is None and eof is None:
        raise JsonRpcError(INVALID_PARAMS, "exec_stdin requires at least one of 'data' or 'eof'")

    payload: dict[str, Any] = {}
    if data is not None:
        payload["data_b64"] = base64.b64encode(data.encode("utf-8")).decode("ascii")
    if eof is not None:
        payload["eof"] = bool(eof)

    resp = client._request(
        "POST",
        f"/v1/sandboxes/{jid}/exec/{eid}/stdin",
        json_body=payload,
        idempotent=False,
        is_exec=True,
    )
    parsed = client._try_parse_json(resp)
    if isinstance(parsed, Mapping):
        return tool_result(dict(parsed))
    return tool_result(
        {
            "exec_id": eid,
            "bytes_written": len(data.encode("utf-8")) if data is not None else 0,
            "eof": bool(eof) if eof is not None else False,
        }
    )


def _handle_exec_kill(client: Client, _config: McpConfig, args: dict[str, Any]) -> dict[str, Any]:
    res = client.exec_handle(args["sandbox_id"], args["exec_id"]).kill(signal=args.get("signal"))
    return tool_result(
        {
            "exec_id": res.exec_id,
            "signaled": res.signaled,
            "signal": res.signal,
        }
    )


# ---------------------------------------------------------------------------
# Wave 4 state & checkpoint primitive handlers
# ---------------------------------------------------------------------------


def _handle_sandbox_snapshot(client: Client, config: McpConfig, args: dict[str, Any]) -> dict[str, Any]:
    jid = validate_job_id(args["sandbox_id"])
    mode_str = args.get("mode", "stop")
    gpu = bool(args.get("gpu", False))

    try:
        if gpu:
            if _callable_accepts_kwarg(client.snapshot_sandbox, "gpu"):
                snap = client.snapshot_sandbox(jid, mode=mode_str, gpu=True)
            else:
                mode_enum = SnapshotMode.coerce(mode_str)
                resp = client._request(
                    "POST",
                    f"/v1/sandboxes/{jid}/snapshot",
                    json_body={"mode": mode_enum.value, "gpu": True},
                    idempotent=False,
                )
                parsed = client._try_parse_json(resp)
                if not isinstance(parsed, Mapping):
                    return tool_error("expected JSON object from POST /v1/sandboxes/{id}/snapshot")
                snap = Snapshot.from_dict(parsed, source_job_id=jid, mode=mode_enum)
        else:
            snap = client.snapshot_sandbox(jid, mode=mode_str)
    except ApiError as exc:
        if exc.status == 409:
            hint = (
                "Active CUDA/GPU conflict during snapshot (HTTP 409). "
                "Retry with gpu=true if you intend to opt in to GPU checkpointing."
                if not gpu
                else "Snapshot GPU conflict (HTTP 409)."
            )
            return tool_error(
                f"{hint} Server response: {exc.message}",
                code=exc.code or "gpu_conflict",
                status=409,
                extra_secrets=config.secret_values(),
            )
        raise

    return tool_result(
        {
            "snapshot_id": snap.snapshot_id,
            "source_job_id": snap.source_job_id or jid,
            "mode": snap.mode.value if snap.mode is not None else mode_str,
            "manifest_digest": snap.manifest_digest,
            "captured_parts": snap.captured_parts,
            "gpu": gpu,
        }
    )


def _handle_sandbox_clone(client: Client, _config: McpConfig, args: dict[str, Any]) -> dict[str, Any]:
    snap_id = validate_snapshot_id(args["snapshot_id"], "snapshot_id")
    count = int(args.get("count", 1))
    cpu_millis = args.get("cpu_millis")
    memory_mib = args.get("memory_mib")
    env = args.get("env")
    vcpus = (cpu_millis / 1000.0) if cpu_millis is not None else None

    clones: list[dict[str, Any]] = []
    clone_accepts_env = _callable_accepts_kwarg(client.clone_sandbox, "env")

    for _ in range(count):
        if env is not None and not clone_accepts_env:
            payload: dict[str, Any] = {"tier": "on-demand", "wait": True, "env": dict(env)}
            if vcpus is not None:
                payload["vcpus"] = vcpus
            if memory_mib is not None:
                payload["ram_mib"] = memory_mib
            resp = client._request(
                "POST",
                f"/v1/snapshots/{snap_id}/clone",
                json_body=payload,
                extra_headers={"Idempotency-Key": generate_request_id()},
                idempotent=True,
            )
            info = client._parse_sandbox_response(resp)
        else:
            kwargs: dict[str, Any] = {
                "vcpus": vcpus,
                "ram_mib": memory_mib,
                "wait": True,
            }
            if env is not None:
                kwargs["env"] = env
            info = client.clone_sandbox(snap_id, **kwargs)
        clones.append(_sandbox_info_dict(info))

    result: dict[str, Any] = {
        "snapshot_id": snap_id,
        "count": len(clones),
        "sandboxes": clones,
    }
    if len(clones) == 1:
        result["sandbox_id"] = clones[0]["sandbox_id"]
    return tool_result(result)


def _handle_sandbox_image(client: Client, _config: McpConfig, args: dict[str, Any]) -> dict[str, Any]:
    jid = validate_job_id(args["sandbox_id"])
    name = args["name"]
    tag = args.get("tag")
    sb = _attach_sandbox(client, jid)

    sdk_method = getattr(sb, "image", None)
    if callable(sdk_method):
        kwargs: dict[str, Any] = {"name": name}
        if tag is not None and _callable_accepts_kwarg(sdk_method, "tag"):
            kwargs["tag"] = tag
        res = sdk_method(**kwargs)
        return tool_result(_serialize_any(res))

    payload: dict[str, Any] = {"name": name}
    if tag is not None:
        payload["tag"] = tag
    resp = client._request(
        "POST",
        f"/v1/sandboxes/{jid}/image",
        json_body=payload,
        idempotent=False,
    )
    parsed = client._try_parse_json(resp)
    if isinstance(parsed, Mapping):
        return tool_result(dict(parsed))
    return tool_result({"sandbox_id": jid, "name": name, "tag": tag})


def _handle_sandbox_diff(client: Client, _config: McpConfig, args: dict[str, Any]) -> dict[str, Any]:
    jid = validate_job_id(args["sandbox_id"])
    since = args.get("since")
    include_patch = bool(args.get("include_patch", False))
    max_patch_bytes = args.get("max_patch_bytes")
    sb = _attach_sandbox(client, jid)

    sdk_method = getattr(sb, "diff", None)
    if callable(sdk_method):
        kwargs: dict[str, Any] = {}
        if since is not None:
            kwargs["since"] = since
        if _callable_accepts_kwarg(sdk_method, "include_patch"):
            kwargs["include_patch"] = include_patch
        if max_patch_bytes is not None and _callable_accepts_kwarg(sdk_method, "max_patch_bytes"):
            kwargs["max_patch_bytes"] = max_patch_bytes
        res = sdk_method(**kwargs)
        return tool_result(_serialize_any(res))

    params: list[tuple[str, str]] = []
    if since is not None:
        params.append(("since", str(since)))
    if include_patch:
        params.append(("include_patch", "true"))
    if max_patch_bytes is not None:
        params.append(("max_patch_bytes", str(int(max_patch_bytes))))
    qs = f"?{urllib.parse.urlencode(params)}" if params else ""
    resp = client._request("GET", f"/v1/sandboxes/{jid}/diff{qs}")
    parsed = client._try_parse_json(resp)
    if isinstance(parsed, Mapping):
        return tool_result(dict(parsed))
    return tool_result({"sandbox_id": jid, "changes": []})


def _handle_sandbox_rollback(client: Client, _config: McpConfig, args: dict[str, Any]) -> dict[str, Any]:
    jid = validate_job_id(args["sandbox_id"])
    snap_id = validate_snapshot_id(args["snapshot_id"], "snapshot_id")
    sb = _attach_sandbox(client, jid)

    sdk_method = getattr(sb, "rollback", None)
    if callable(sdk_method):
        res = sdk_method(snap_id)
        return tool_result(_serialize_any(res))

    resp = client._request(
        "POST",
        f"/v1/sandboxes/{jid}/rollback",
        json_body={"snapshot_id": snap_id},
        idempotent=False,
    )
    parsed = client._try_parse_json(resp)
    if isinstance(parsed, Mapping):
        return tool_result(dict(parsed))
    return tool_result({"sandbox_id": jid, "snapshot_id": snap_id, "ok": True})


# ---------------------------------------------------------------------------
# Desktop handlers (`DesktopSandbox`)
# ---------------------------------------------------------------------------


def _handle_desktop_geometry(client: Client, _config: McpConfig, args: dict[str, Any]) -> dict[str, Any]:
    sb = _attach_sandbox(client, args["sandbox_id"])
    width, height = DesktopSandbox.from_sandbox(sb).geometry()
    return tool_result(
        {
            "sandbox_id": sb.id,
            "width": width,
            "height": height,
        }
    )


def _handle_desktop_screenshot(client: Client, _config: McpConfig, args: dict[str, Any]) -> dict[str, Any]:
    sb = _attach_sandbox(client, args["sandbox_id"])
    timeout = float(args.get("timeout_secs", 30.0))
    png_bytes = DesktopSandbox.from_sandbox(sb).screenshot(timeout=timeout)
    b64 = base64.b64encode(png_bytes).decode("ascii")
    summary = json.dumps(
        {
            "sandbox_id": sb.id,
            "mime_type": "image/png",
            "bytes": len(png_bytes),
        },
        sort_keys=True,
        separators=(",", ":"),
    )
    return tool_result(
        [
            image_content(b64, mime_type="image/png"),
            text_content(summary),
        ]
    )


def _handle_desktop_click(client: Client, _config: McpConfig, args: dict[str, Any]) -> dict[str, Any]:
    sb = _attach_sandbox(client, args["sandbox_id"])
    x = int(args["x"])
    y = int(args["y"])
    button = int(args.get("button", 1))
    DesktopSandbox.from_sandbox(sb).click(x, y, button=button)
    return tool_result(
        {
            "ok": True,
            "sandbox_id": sb.id,
            "x": x,
            "y": y,
            "button": button,
        }
    )


def _handle_desktop_type(client: Client, _config: McpConfig, args: dict[str, Any]) -> dict[str, Any]:
    sb = _attach_sandbox(client, args["sandbox_id"])
    text = args["text"]
    DesktopSandbox.from_sandbox(sb).type_text(text)
    return tool_result(
        {
            "ok": True,
            "sandbox_id": sb.id,
            "chars": len(text),
        }
    )


def _handle_desktop_press(client: Client, _config: McpConfig, args: dict[str, Any]) -> dict[str, Any]:
    sb = _attach_sandbox(client, args["sandbox_id"])
    key = args["key"]
    DesktopSandbox.from_sandbox(sb).press(key)
    return tool_result(
        {
            "ok": True,
            "sandbox_id": sb.id,
            "key": key,
        }
    )


# ---------------------------------------------------------------------------
# Tool registry (all 27 tools)
# ---------------------------------------------------------------------------

_ENV_SCHEMA: dict[str, Any] = {
    "type": "object",
    "description": "Environment variables as string key-value pairs.",
    "additionalProperties": {"type": "string"},
}

_COMMAND_SCHEMA: dict[str, Any] = {
    "type": ["array", "string"],
    "description": "Command argv list (preferred) or shell command string (executed via sh -c).",
    "items": {"type": "string"},
    "minItems": 1,
    "minLength": 1,
}

TOOL_SPECS: tuple[ToolSpec, ...] = (
    # --- Sandbox lifecycle (4) ---
    ToolSpec(
        name="sandbox_create",
        description="Create a new rvisor sandbox (or Vivid desktop sandbox with noVNC & CDP URLs when desktop=true).",
        input_schema={
            "type": "object",
            "additionalProperties": False,
            "properties": {
                "image": {"type": "string", "minLength": 1, "description": "OCI image or named rvisor image reference."},
                "cpu_millis": {"type": "integer", "minimum": 1, "description": "CPU reservation in millicores (1000 = 1 vCPU)."},
                "memory_mib": {"type": "integer", "minimum": 1, "description": "Memory reservation in MiB."},
                "env": _ENV_SCHEMA,
                "runtime": {"type": "string", "enum": ["warden", "vivid", "bare"], "description": "Isolation runtime."},
                "regions": {
                    "type": "array",
                    "items": {"type": "string", "minLength": 1},
                    "minItems": 1,
                    "description": "Preferred placement regions.",
                },
                "meshes": {
                    "type": "array",
                    "items": {"type": "string", "minLength": 1},
                    "description": "Optional mesh networks to join.",
                },
                "desktop": {
                    "type": "boolean",
                    "description": "When true, boot a Vivid desktop sandbox and return vnc_url and cdp_url.",
                },
            },
        },
        handler=_handle_sandbox_create,
    ),
    ToolSpec(
        name="sandbox_list",
        description="List rvisor sandboxes with optional state filter and cursor pagination.",
        input_schema={
            "type": "object",
            "additionalProperties": False,
            "properties": {
                "state": {"type": "string", "minLength": 1, "description": "Filter by sandbox state (e.g. running, stopped)."},
                "limit": {"type": "integer", "minimum": 1, "maximum": 1000, "description": "Maximum number of sandboxes to return."},
                "cursor": {"type": "string", "minLength": 1, "description": "Opaque pagination cursor."},
            },
        },
        handler=_handle_sandbox_list,
    ),
    ToolSpec(
        name="sandbox_get",
        description="Inspect metadata and current state of a sandbox by ID.",
        input_schema={
            "type": "object",
            "additionalProperties": False,
            "required": ["sandbox_id"],
            "properties": {
                "sandbox_id": {"type": "string", "minLength": 1, "description": "Sandbox job ID (job-...)."},
            },
        },
        handler=_handle_sandbox_get,
    ),
    ToolSpec(
        name="sandbox_terminate",
        description="Terminate a running sandbox.",
        input_schema={
            "type": "object",
            "additionalProperties": False,
            "required": ["sandbox_id"],
            "properties": {
                "sandbox_id": {"type": "string", "minLength": 1, "description": "Sandbox job ID (job-...)."},
                "grace_secs": {"type": "number", "minimum": 0, "description": "Optional graceful shutdown period in seconds."},
            },
        },
        handler=_handle_sandbox_terminate,
    ),
    # --- Direct Filesystem (7) ---
    ToolSpec(
        name="fs_stat",
        description="Stat a file or directory directly inside a sandbox filesystem.",
        input_schema={
            "type": "object",
            "additionalProperties": False,
            "required": ["sandbox_id", "path"],
            "properties": {
                "sandbox_id": {"type": "string", "minLength": 1},
                "path": {"type": "string", "minLength": 1},
            },
        },
        handler=_handle_fs_stat,
    ),
    ToolSpec(
        name="fs_ls",
        description="List directory entries inside a sandbox filesystem (optionally recursively).",
        input_schema={
            "type": "object",
            "additionalProperties": False,
            "required": ["sandbox_id"],
            "properties": {
                "sandbox_id": {"type": "string", "minLength": 1},
                "path": {"type": "string", "minLength": 1, "description": "Directory path (default '/')."},
                "recursive": {"type": "boolean", "description": "Recursively traverse subdirectories (default false)."},
            },
        },
        handler=_handle_fs_ls,
    ),
    ToolSpec(
        name="fs_read",
        description="Read a file from a sandbox filesystem with safe byte capping (utf-8 or base64).",
        input_schema={
            "type": "object",
            "additionalProperties": False,
            "required": ["sandbox_id", "path"],
            "properties": {
                "sandbox_id": {"type": "string", "minLength": 1},
                "path": {"type": "string", "minLength": 1},
                "max_bytes": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": MAX_FS_READ_BYTES,
                    "description": f"Maximum bytes to read (default {DEFAULT_FS_READ_BYTES}, max {MAX_FS_READ_BYTES}).",
                },
                "encoding": {
                    "type": "string",
                    "enum": ["utf-8", "base64"],
                    "description": "Output encoding (default 'utf-8').",
                },
            },
        },
        handler=_handle_fs_read,
    ),
    ToolSpec(
        name="fs_write",
        description="Write a file directly into a sandbox filesystem (atomic by default).",
        input_schema={
            "type": "object",
            "additionalProperties": False,
            "required": ["sandbox_id", "path", "content"],
            "properties": {
                "sandbox_id": {"type": "string", "minLength": 1},
                "path": {"type": "string", "minLength": 1},
                "content": {"type": "string"},
                "encoding": {"type": "string", "enum": ["utf-8", "base64"]},
                "atomic": {"type": "boolean", "description": "Write atomically via temp+rename (default true)."},
                "mode": {"type": "integer", "minimum": 0, "maximum": 0xFFFFFFFF, "description": "Optional POSIX mode bits."},
            },
        },
        handler=_handle_fs_write,
    ),
    ToolSpec(
        name="fs_mkdir",
        description="Create a directory inside a sandbox filesystem.",
        input_schema={
            "type": "object",
            "additionalProperties": False,
            "required": ["sandbox_id", "path"],
            "properties": {
                "sandbox_id": {"type": "string", "minLength": 1},
                "path": {"type": "string", "minLength": 1},
                "parents": {"type": "boolean", "description": "Create missing parent directories (default true)."},
                "mode": {"type": "integer", "minimum": 0, "maximum": 0xFFFFFFFF},
            },
        },
        handler=_handle_fs_mkdir,
    ),
    ToolSpec(
        name="fs_rm",
        description="Remove a file or directory inside a sandbox filesystem.",
        input_schema={
            "type": "object",
            "additionalProperties": False,
            "required": ["sandbox_id", "path"],
            "properties": {
                "sandbox_id": {"type": "string", "minLength": 1},
                "path": {"type": "string", "minLength": 1},
                "recursive": {"type": "boolean", "description": "Remove directories recursively (default false)."},
            },
        },
        handler=_handle_fs_rm,
    ),
    ToolSpec(
        name="fs_mv",
        description="Move or rename a file or directory inside a sandbox filesystem.",
        input_schema={
            "type": "object",
            "additionalProperties": False,
            "required": ["sandbox_id", "src", "dst"],
            "properties": {
                "sandbox_id": {"type": "string", "minLength": 1},
                "src": {"type": "string", "minLength": 1},
                "dst": {"type": "string", "minLength": 1},
            },
        },
        handler=_handle_fs_mv,
    ),
    # --- Exec (6) ---
    ToolSpec(
        name="exec_run",
        description="Run a command synchronously inside a sandbox with bounded output truncation.",
        input_schema={
            "type": "object",
            "additionalProperties": False,
            "required": ["sandbox_id", "command"],
            "properties": {
                "sandbox_id": {"type": "string", "minLength": 1},
                "command": _COMMAND_SCHEMA,
                "cwd": {"type": "string", "minLength": 1},
                "env": _ENV_SCHEMA,
                "timeout_secs": {"type": "number", "minimum": 0.001, "maximum": 3600},
            },
        },
        handler=_handle_exec_run,
    ),
    ToolSpec(
        name="exec_start",
        description="Start a managed background command inside a sandbox and return its exec_id.",
        input_schema={
            "type": "object",
            "additionalProperties": False,
            "required": ["sandbox_id", "command"],
            "properties": {
                "sandbox_id": {"type": "string", "minLength": 1},
                "command": _COMMAND_SCHEMA,
                "cwd": {"type": "string", "minLength": 1},
                "env": _ENV_SCHEMA,
                "timeout_secs": {"type": "number", "minimum": 0.001, "maximum": 3600},
            },
        },
        handler=_handle_exec_start,
    ),
    ToolSpec(
        name="exec_status",
        description="Poll the status of a managed background exec session.",
        input_schema={
            "type": "object",
            "additionalProperties": False,
            "required": ["sandbox_id", "exec_id"],
            "properties": {
                "sandbox_id": {"type": "string", "minLength": 1},
                "exec_id": {"type": "string", "minLength": 1},
            },
        },
        handler=_handle_exec_status,
    ),
    ToolSpec(
        name="exec_output",
        description="Read buffered stdout/stderr output from a managed exec session.",
        input_schema={
            "type": "object",
            "additionalProperties": False,
            "required": ["sandbox_id", "exec_id"],
            "properties": {
                "sandbox_id": {"type": "string", "minLength": 1},
                "exec_id": {"type": "string", "minLength": 1},
                "stdout_offset": {"type": "integer", "minimum": 0},
                "stderr_offset": {"type": "integer", "minimum": 0},
                "max_bytes": {"type": "integer", "minimum": 1, "maximum": MAX_FS_READ_BYTES},
            },
        },
        handler=_handle_exec_output,
    ),
    ToolSpec(
        name="exec_stdin",
        description="Write UTF-8 stdin data and/or signal EOF to a running managed exec session.",
        input_schema={
            "type": "object",
            "additionalProperties": False,
            "required": ["sandbox_id", "exec_id"],
            "properties": {
                "sandbox_id": {"type": "string", "minLength": 1},
                "exec_id": {"type": "string", "minLength": 1},
                "data": {"type": "string", "description": "UTF-8 text to send to stdin."},
                "eof": {"type": "boolean", "description": "Close stdin after writing."},
            },
        },
        handler=_handle_exec_stdin,
    ),
    ToolSpec(
        name="exec_kill",
        description="Send a POSIX signal to a running managed exec session.",
        input_schema={
            "type": "object",
            "additionalProperties": False,
            "required": ["sandbox_id", "exec_id"],
            "properties": {
                "sandbox_id": {"type": "string", "minLength": 1},
                "exec_id": {"type": "string", "minLength": 1},
                "signal": {"type": "integer", "minimum": 1, "maximum": 64},
            },
        },
        handler=_handle_exec_kill,
    ),
    # --- Wave 4 State & Checkpoint Primitives (5) ---
    ToolSpec(
        name="sandbox_snapshot",
        description="Capture a sandbox snapshot (opt-in GPU capture defaults to gpu=false).",
        input_schema={
            "type": "object",
            "additionalProperties": False,
            "required": ["sandbox_id"],
            "properties": {
                "sandbox_id": {"type": "string", "minLength": 1},
                "mode": {"type": "string", "enum": ["stop", "live", "fork", "template"]},
                "gpu": {"type": "boolean", "description": "Opt-in GPU checkpoint capture (default false)."},
            },
        },
        handler=_handle_sandbox_snapshot,
    ),
    ToolSpec(
        name="sandbox_clone",
        description="Clone one or more independent sandboxes (1..=64) from a snapshot.",
        input_schema={
            "type": "object",
            "additionalProperties": False,
            "required": ["snapshot_id"],
            "properties": {
                "snapshot_id": {"type": "string", "minLength": 1},
                "count": {"type": "integer", "minimum": 1, "maximum": MAX_CLONE_COUNT},
                "cpu_millis": {"type": "integer", "minimum": 1},
                "memory_mib": {"type": "integer", "minimum": 1},
                "env": _ENV_SCHEMA,
            },
        },
        handler=_handle_sandbox_clone,
    ),
    ToolSpec(
        name="sandbox_image",
        description="Export a sandbox's filesystem as a named immutable image.",
        input_schema={
            "type": "object",
            "additionalProperties": False,
            "required": ["sandbox_id", "name"],
            "properties": {
                "sandbox_id": {"type": "string", "minLength": 1},
                "name": {"type": "string", "minLength": 1},
                "tag": {"type": "string", "minLength": 1},
            },
        },
        handler=_handle_sandbox_image,
    ),
    ToolSpec(
        name="sandbox_diff",
        description="Inspect host-side filesystem overlay diff for a sandbox.",
        input_schema={
            "type": "object",
            "additionalProperties": False,
            "required": ["sandbox_id"],
            "properties": {
                "sandbox_id": {"type": "string", "minLength": 1},
                "since": {"type": "string", "minLength": 1},
                "include_patch": {"type": "boolean"},
                "max_patch_bytes": {"type": "integer", "minimum": 1, "maximum": MAX_FS_READ_BYTES},
            },
        },
        handler=_handle_sandbox_diff,
    ),
    ToolSpec(
        name="sandbox_rollback",
        description="Roll a sandbox back in place to a previous snapshot.",
        input_schema={
            "type": "object",
            "additionalProperties": False,
            "required": ["sandbox_id", "snapshot_id"],
            "properties": {
                "sandbox_id": {"type": "string", "minLength": 1},
                "snapshot_id": {"type": "string", "minLength": 1},
            },
        },
        handler=_handle_sandbox_rollback,
    ),
    # --- Desktop (5) ---
    ToolSpec(
        name="desktop_geometry",
        description="Query the X11 screen width and height of a Vivid desktop sandbox.",
        input_schema={
            "type": "object",
            "additionalProperties": False,
            "required": ["sandbox_id"],
            "properties": {
                "sandbox_id": {"type": "string", "minLength": 1},
            },
        },
        handler=_handle_desktop_geometry,
    ),
    ToolSpec(
        name="desktop_screenshot",
        description="Capture a PNG screenshot of a Vivid desktop sandbox as an MCP image content block.",
        input_schema={
            "type": "object",
            "additionalProperties": False,
            "required": ["sandbox_id"],
            "properties": {
                "sandbox_id": {"type": "string", "minLength": 1},
                "timeout_secs": {"type": "number", "minimum": 1, "maximum": 300},
            },
        },
        handler=_handle_desktop_screenshot,
    ),
    ToolSpec(
        name="desktop_click",
        description="Move the cursor to (x, y) and click a mouse button inside a Vivid desktop sandbox.",
        input_schema={
            "type": "object",
            "additionalProperties": False,
            "required": ["sandbox_id", "x", "y"],
            "properties": {
                "sandbox_id": {"type": "string", "minLength": 1},
                "x": {"type": "integer", "minimum": 0},
                "y": {"type": "integer", "minimum": 0},
                "button": {"type": "integer", "minimum": 1, "maximum": 5},
            },
        },
        handler=_handle_desktop_click,
    ),
    ToolSpec(
        name="desktop_type",
        description="Type literal text into the focused window of a Vivid desktop sandbox.",
        input_schema={
            "type": "object",
            "additionalProperties": False,
            "required": ["sandbox_id", "text"],
            "properties": {
                "sandbox_id": {"type": "string", "minLength": 1},
                "text": {"type": "string", "minLength": 1},
            },
        },
        handler=_handle_desktop_type,
    ),
    ToolSpec(
        name="desktop_press",
        description="Send an X11 keysym or key chord (e.g. 'Return', 'ctrl+l') to a Vivid desktop sandbox.",
        input_schema={
            "type": "object",
            "additionalProperties": False,
            "required": ["sandbox_id", "key"],
            "properties": {
                "sandbox_id": {"type": "string", "minLength": 1},
                "key": {"type": "string", "minLength": 1},
            },
        },
        handler=_handle_desktop_press,
    ),
)

TOOLS_BY_NAME: dict[str, ToolSpec] = {spec.name: spec for spec in TOOL_SPECS}
