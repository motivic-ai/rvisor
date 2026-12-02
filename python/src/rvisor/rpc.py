"""`rvisor-rpc` (`RVRP` v2) transport for the sandbox lifecycle calls.

`rvrpc_runtime.py` and `rvisor_edge_rvrpc.py` are byte-identical copies of the stdlib-only
runtime and `rvrpc-codegen` stubs in `crates/rvisor-rpc/python/` (checked by
`tests/test_rpc_edge.py`).
"""

from __future__ import annotations

import os
import threading
from typing import Callable, Mapping, TypeVar

from . import rvisor_edge_rvrpc as edge
from .ids import format_job_id, format_worker_id, parse_job_id
from .errors import (
    ApiError,
    ConfigurationError,
    NotFoundError,
    TimeoutError as RvisorTimeoutError,
    TransportError,
    UnsupportedOperationError,
)
from .rvrpc_runtime import RvrpClientConn, RvrpError, StatusCode
from .types import (
    CreateMode,
    JobTier,
    PreemptionOutcome,
    SandboxInfo,
    Snapshot,
    SnapshotMode,
    TerminateOutcome,
    TerminateResponse,
)

T = TypeVar("T")

ENV_RPC_URL = "RVISOR_RPC_URL"
ENV_RPC_CA_CERT = "RVISOR_RPC_CA_CERT"
ENV_RPC_SERVER_NAME = "RVISOR_RPC_SERVER_NAME"

_HTTP_STATUS = {
    StatusCode.INVALID_ARGUMENT: 400,
    StatusCode.OUT_OF_RANGE: 400,
    StatusCode.UNAUTHENTICATED: 401,
    StatusCode.PERMISSION_DENIED: 403,
    StatusCode.ALREADY_EXISTS: 409,
    StatusCode.FAILED_PRECONDITION: 409,
    StatusCode.ABORTED: 409,
    StatusCode.RESOURCE_EXHAUSTED: 429,
    StatusCode.CANCELLED: 499,
    StatusCode.UNAVAILABLE: 503,
    StatusCode.DRAINING: 503,
}
_TIER = {JobTier.ON_DEMAND: edge.JobTier.ON_DEMAND, JobTier.SPOT: edge.JobTier.SPOT}
_TIER_BACK = {v: k for k, v in _TIER.items()}
_PREEMPTION = {
    PreemptionOutcome.MOVE: edge.PreemptionOutcome.MOVE,
    PreemptionOutcome.STOP: edge.PreemptionOutcome.STOP,
    PreemptionOutcome.TERMINATE: edge.PreemptionOutcome.TERMINATE,
}
_PREEMPTION_BACK = {v: k for k, v in _PREEMPTION.items()}
_STATE = {
    edge.SandboxState.PENDING: "pending",
    edge.SandboxState.RUNNING: "running",
    edge.SandboxState.EXITED: "exited",
    edge.SandboxState.STOPPED: "stopped",
}
_SNAPSHOT_MODE = {
    SnapshotMode.FORK: edge.SnapshotMode.FORK,
    SnapshotMode.STOP: edge.SnapshotMode.STOP,
}


def is_rpc_url(url: str | None) -> bool:
    return bool(url) and url.strip().startswith(("rvrp://", "rvrps://"))


def resolve_rpc_url(env: Mapping[str, str] | None = None) -> str | None:
    source = os.environ if env is None else env
    return source.get(ENV_RPC_URL, "").strip() or None


def parse_rpc_url(url: str) -> tuple[str, int, bool]:
    """Split `rvrp://host:port` / `rvrps://host:port` into `(host, port, tls)`."""
    raw = url.strip().rstrip("/")
    tls = raw.startswith("rvrps://")
    if not (tls or raw.startswith("rvrp://")):
        raise ConfigurationError(f"unsupported RPC URL {raw!r} (expected rvrp:// or rvrps://)")
    rest = raw.split("://", 1)[1]
    host, sep, port_s = rest.rpartition(":")
    host = host.strip("[]")
    if not sep or not host or not port_s.isdigit() or any(c in rest for c in "/@?#"):
        raise ConfigurationError(f"RPC URL {raw!r} must be host:port")
    port = int(port_s)
    if not 0 < port < 65536:
        raise ConfigurationError(f"RPC URL {raw!r} has an invalid port")
    return host, port, tls


def map_rpc_error(err: RvrpError, what: str) -> Exception:
    """Map an `RVRP` status onto the SDK's HTTP-shaped exceptions."""
    msg = f"rvrp:{what}: {err.message}"
    code = err.code.name.lower()
    if err.code == StatusCode.NOT_FOUND:
        return NotFoundError(404, msg, code=code)
    if err.code == StatusCode.UNIMPLEMENTED:
        return UnsupportedOperationError(501, msg, code=code)
    if err.code == StatusCode.DEADLINE_EXCEEDED:
        return RvisorTimeoutError(msg)
    return ApiError(_HTTP_STATUS.get(err.code, 500), msg, code=code)


class RpcTransport:
    """One lazily (re)connected multiplexed `RvrpClientConn` shared by all threads."""

    def __init__(
        self,
        url: str,
        *,
        api_key: str | None = None,
        timeout: float = 30.0,
        ca_cert: str | None = None,
        server_name: str | None = None,
        env: Mapping[str, str] | None = None,
    ) -> None:
        source = os.environ if env is None else env
        self.url = url.strip().rstrip("/")
        host, port, tls = parse_rpc_url(self.url)
        self._addr = f"[{host}]:{port}" if ":" in host else f"{host}:{port}"
        self._api_key = api_key
        self._deadline_ms = max(1, int(timeout * 1000))
        self._conn_kwargs: dict[str, object] = {"connect_timeout": min(timeout, 5.0)}
        if tls:
            ca = ca_cert or source.get(ENV_RPC_CA_CERT, "").strip()
            if not ca:
                raise ConfigurationError(f"{self.url} needs a CA certificate (set {ENV_RPC_CA_CERT})")
            self._conn_kwargs["ca_cert_path"] = ca
            self._conn_kwargs["server_hostname"] = (
                server_name or source.get(ENV_RPC_SERVER_NAME, "").strip() or host
            )
        self._lock = threading.Lock()
        self._conn: RvrpClientConn | None = None

    def _connection(self, stale: RvrpClientConn | None = None) -> RvrpClientConn:
        with self._lock:
            conn = self._conn
            if conn is not None and conn is not stale and not conn.is_draining():
                return conn
            if conn is not None:
                conn.close()
            self._conn = None
            try:
                self._conn = RvrpClientConn(self._addr, **self._conn_kwargs)
            except RvrpError as exc:
                raise map_rpc_error(exc, "connect") from exc
            except OSError as exc:
                raise TransportError(f"RVRP connect {self._addr}: {exc}") from exc
            return self._conn

    def _dead(self, conn: RvrpClientConn) -> bool:
        if conn.is_draining():
            return True
        try:
            conn.ping(timeout=self._deadline_ms / 1000.0)
        except RvrpError:
            return True
        return False

    def _with_conn(self, what: str, fn: Callable[[RvrpClientConn], T]) -> T:
        """Run `fn`, and once more on a fresh connection only when the shared one is dead."""
        conn = self._connection()
        try:
            return fn(conn)
        except RvrpError as exc:
            if exc.code != StatusCode.UNAVAILABLE or not self._dead(conn):
                raise map_rpc_error(exc, what) from exc
        try:
            return fn(self._connection(stale=conn))
        except RvrpError as exc:
            raise map_rpc_error(exc, what) from exc

    def _call(self, method: int, body: bytes, what: str) -> bytes:
        return self._with_conn(
            what,
            lambda c: c.call_unary(
                method, body, deadline_ms=self._deadline_ms, auth_token=self._api_key
            ),
        )

    def ping(self) -> float:
        return self._with_conn("PING", lambda c: c.ping(timeout=self._deadline_ms / 1000.0))

    def create_sandbox(
        self,
        *,
        request_id: str,
        spec_digest: str | None,
        image_digest: str | None,
        tier: JobTier,
        preemption_outcome: PreemptionOutcome,
        cpu_millis: int | None,
        memory_mib: int | None,
        wait_ready: bool | None,
        name: str | None = None,
    ) -> SandboxInfo:
        req = edge.CreateSandboxRequest(
            request_id=bytes.fromhex(request_id),
            spec_digest=bytes.fromhex(spec_digest) if spec_digest else bytes(32),
            image_digest=bytes.fromhex(image_digest) if image_digest else bytes(32),
            tier=_TIER[tier],
            preemption=_PREEMPTION[preemption_outcome],
            wait_ready=bool(wait_ready),
            cpu_millis=int(cpu_millis or 0),
            memory_mib=int(memory_mib or 0),
            name=name or "",
        )
        raw = self._call(edge.METHOD_CREATE_SANDBOX, req.encode(), "CreateSandbox")
        resp = edge.CreateSandboxResponse.decode(raw)
        return SandboxInfo(
            job_id=format_job_id(resp.job_shard, resp.job_seq),
            state=_STATE[resp.state],
            tier=tier,
            preemption_outcome=preemption_outcome,
            spec_digest=spec_digest,
            image_digest=image_digest,
            **_placement(resp.worker_id, resp.attempt, resp.epoch),
        )

    def restore_sandbox(
        self,
        *,
        request_id: str,
        manifest_digest: str | None,
        mode: CreateMode,
        job_id: str | None,
        tier: JobTier,
        preemption_outcome: PreemptionOutcome,
        cpu_millis: int | None,
        memory_mib: int | None,
        wait_ready: bool | None,
        name: str | None = None,
    ) -> SandboxInfo:
        if mode == CreateMode.CLONE:
            rpc_mode = edge.RestoreMode.CLONE
            shard, seq = 0, 0
        else:
            rpc_mode = edge.RestoreMode.RESUME
            assert job_id is not None
            shard, seq = parse_job_id(job_id)
        req = edge.RestoreSandboxRequest(
            request_id=bytes.fromhex(request_id),
            manifest_digest=bytes.fromhex(manifest_digest) if manifest_digest is not None else bytes(32),
            mode=rpc_mode,
            job_shard=shard,
            job_seq=seq,
            tier=_TIER[tier],
            preemption=_PREEMPTION[preemption_outcome],
            wait_ready=bool(wait_ready),
            cpu_millis=int(cpu_millis or 0),
            memory_mib=int(memory_mib or 0),
            name=name or "",
        )
        raw = self._call(edge.METHOD_RESTORE_SANDBOX, req.encode(), "RestoreSandbox")
        resp = edge.CreateSandboxResponse.decode(raw)
        return SandboxInfo(
            job_id=format_job_id(resp.job_shard, resp.job_seq),
            state=_STATE[resp.state],
            tier=tier,
            preemption_outcome=preemption_outcome,
            manifest_digest=manifest_digest,
            **_placement(resp.worker_id, resp.attempt, resp.epoch),
        )

    def snapshot_sandbox(self, job_id: str, *, mode: SnapshotMode) -> Snapshot:
        shard, seq = parse_job_id(job_id)
        req = edge.SnapshotSandboxRequest(
            job_shard=shard,
            job_seq=seq,
            mode=_SNAPSHOT_MODE[mode],
        )
        raw = self._call(edge.METHOD_SNAPSHOT_SANDBOX, req.encode(), "SnapshotSandbox")
        resp = edge.SnapshotSandboxResponse.decode(raw)
        digest = resp.manifest_digest.hex()
        return Snapshot(
            snapshot_id=digest,
            manifest_digest=digest,
            source_job_id=format_job_id(resp.job_shard, resp.job_seq),
            mode=mode,
            captured_parts=resp.captured_parts,
        )

    def get_sandbox(self, job_id: str) -> SandboxInfo:
        shard, seq = parse_job_id(job_id)
        req = edge.GetSandboxRequest(job_shard=shard, job_seq=seq)
        raw = self._call(edge.METHOD_GET_SANDBOX, req.encode(), "GetSandbox")
        return _info_from_record(edge.SandboxRecord.decode(raw))

    def list_sandboxes(self) -> list[SandboxInfo]:
        raw = self._call(
            edge.METHOD_LIST_SANDBOXES, edge.ListSandboxesRequest(limit=0).encode(), "ListSandboxes"
        )
        return [_info_from_record(r) for r in edge.ListSandboxesResponse.decode(raw).sandboxes]

    def terminate_sandbox(self, job_id: str, grace_ms: int) -> TerminateResponse:
        shard, seq = parse_job_id(job_id)
        req = edge.TerminateSandboxRequest(
            job_shard=shard, job_seq=seq, grace_ms=min(int(grace_ms), 0xFFFF_FFFF)
        )
        raw = self._call(edge.METHOD_TERMINATE_SANDBOX, req.encode(), "TerminateSandbox")
        status = edge.TerminateSandboxResponse.decode(raw).status
        outcome = TerminateOutcome.ALREADY_EXITED if status == 1 else TerminateOutcome.DELIVERED
        return TerminateResponse(job_id=job_id, status=outcome)

    def stream_exec(
        self,
        job_id: str,
        *,
        stdin: bytes = b"",
        chunk_count: int = 0,
        chunk_bytes: int = 0,
        delay_ms: int = 0,
    ) -> list[edge.ExecStreamChunk]:
        """Send one `StreamExec` request, half-close, and collect every output chunk."""
        shard, seq = parse_job_id(job_id)
        req = edge.ExecStreamRequest(
            job_shard=shard,
            job_seq=seq,
            chunk_count=chunk_count,
            chunk_bytes=chunk_bytes,
            delay_ms=delay_ms,
            stdin_chunk=bytes(stdin),
        )
        chunks: list[edge.ExecStreamChunk] = []
        opened = self._with_conn(
            "StreamExec",
            lambda c: c.open_stream(
                edge.METHOD_STREAM_EXEC, deadline_ms=self._deadline_ms, auth_token=self._api_key
            ),
        )
        try:
            with opened as stream:
                stream.send(req.encode())
                stream.close_send()
                while (raw := stream.recv_next()) is not None:
                    if raw:
                        chunks.append(edge.ExecStreamChunk.decode(raw))
        except RvrpError as exc:
            raise map_rpc_error(exc, "StreamExec") from exc
        return chunks

    def close(self) -> None:
        with self._lock:
            if self._conn is not None:
                self._conn.close()
                self._conn = None


def _placement(worker_id: int, attempt: int, epoch: int) -> dict[str, int | str | None]:
    placed = worker_id != 0
    return {
        "worker_id": format_worker_id(worker_id) if placed else None,
        "attempt": attempt if placed else None,
        "epoch": epoch if placed else None,
    }


def _info_from_record(r: edge.SandboxRecord) -> SandboxInfo:
    """`RVRP` records carry no exit timestamp."""
    stopped = r.state == edge.SandboxState.STOPPED
    exited = stopped or r.state == edge.SandboxState.EXITED or r.exit_reason != edge.SandboxExitReason.NONE
    data: dict[str, object] = {
        "job_id": format_job_id(r.job_shard, r.job_seq),
        "state": _STATE[r.state],
        "tier": _TIER_BACK[r.tier].value,
        "preemption_outcome": _PREEMPTION_BACK[r.preemption].value,
        **_placement(r.worker_id, r.attempt, r.epoch),
    }
    if exited:
        data["exit"] = {
            "reason": r.exit_reason.name.lower() if r.exit_reason else ("moved" if stopped else "exited"),
            "exit_code": r.exit_code,
            "exit_count": max(1, r.exit_count),
        }
    if any(r.last_snapshot):
        data["last_snapshot"] = r.last_snapshot.hex()
    return SandboxInfo.from_dict(data)
