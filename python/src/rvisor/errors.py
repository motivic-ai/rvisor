"""Structured exceptions for the rvisor Python SDK."""

from __future__ import annotations

from typing import TYPE_CHECKING

if TYPE_CHECKING:
    from .types import TunnelCurrent, TunnelGenerationCurrent


class RvisorError(Exception):
    """Base exception for all rvisor SDK errors."""


class ConfigurationError(RvisorError):
    """Invalid or missing SDK configuration (for example, `RVISOR_API_URL`)."""


class TransportError(RvisorError):
    """Network, socket, or HTTP protocol framing error."""


class ApiError(RvisorError):
    """Non-2xx HTTP response returned by the rvisor control plane. `retry_after_s` is the
    response's `Retry-After`, when it carried one."""

    def __init__(
        self,
        status: int,
        message: str,
        *,
        code: str | None = None,
        body: str | None = None,
        retry_after_s: int | None = None,
    ) -> None:
        self.status = status
        self.code = code
        self.message = message
        self.body = body
        self.retry_after_s = retry_after_s
        detail = f"HTTP {status}"
        if code:
            detail += f" ({code})"
        if message:
            detail += f": {message}"
        super().__init__(detail)


class NotFoundError(ApiError):
    """HTTP 404 Not Found error."""


class RevisionConflictError(ApiError):
    """HTTP 409 revision conflict error from `PATCH /v1/functions/<name>`."""

    def __init__(
        self,
        status: int,
        message: str,
        *,
        code: str | None = "revision_conflict",
        body: str | None = None,
        current_revision: int | None = None,
    ) -> None:
        self.current_revision = current_revision
        super().__init__(status, message, code=code, body=body)


class TunnelConflictError(ApiError):
    """HTTP 409 tunnel exposure conflict error (`error == 'tunnel_conflict'`)."""

    def __init__(
        self,
        status: int,
        message: str,
        *,
        current: TunnelCurrent,
        code: str | None = "tunnel_conflict",
        body: str | None = None,
    ) -> None:
        self.current = current
        super().__init__(status, message, code=code, body=body)


class TunnelGenerationConflictError(ApiError):
    """HTTP 409 tunnel rotation generation conflict (`error == 'tunnel_generation_conflict'`)."""

    def __init__(
        self,
        status: int,
        message: str,
        *,
        current: TunnelGenerationCurrent,
        code: str | None = "tunnel_generation_conflict",
        body: str | None = None,
    ) -> None:
        self.current = current
        super().__init__(status, message, code=code, body=body)


class TunnelNotTokenAuthError(ApiError):
    """HTTP 409 attempt to rotate a public tunnel (`error == 'tunnel_not_token_auth'`)."""


class TunnelLimitError(ApiError):
    """Tunnel limit exceeded (`409 too_many_tunnels`): either the per-sandbox limit
    (16 active tunnels) or the server-wide limit (16,384 active tunnels)."""


class TunnelGoneError(RvisorError):
    """A tunnel handle refers to a tunnel that no longer exists or was replaced."""

    def __init__(
        self,
        job_id: str,
        port: int,
        tunnel_id: str,
        message: str = "",
        *,
        replaced_by: str | None = None,
    ) -> None:
        self.job_id = job_id
        self.port = port
        self.tunnel_id = tunnel_id
        self.replaced_by = replaced_by
        if not message:
            if replaced_by is not None:
                message = (
                    f"tunnel {tunnel_id} on {job_id}:{port} was replaced by {replaced_by}"
                )
            else:
                message = f"tunnel {tunnel_id} on {job_id}:{port} is no longer live"
        self.message = message
        super().__init__(message)


class UnsupportedOperationError(ApiError):
    """HTTP 501 Not Implemented (for example, M2/M3 endpoint on a G1 server)."""


class RvisorTimeoutError(RvisorError, TimeoutError):
    """Timed out waiting for a sandbox state transition or operation."""


class ExecTimeoutError(ApiError, RvisorTimeoutError):
    """HTTP 408 `exec_timeout`: command exceeded its execution timeout."""

    def __init__(
        self,
        status: int,
        message: str,
        *,
        code: str | None = None,
        body: str | None = None,
        timeout_ms: int | None = None,
    ) -> None:
        self.timeout_ms = timeout_ms
        super().__init__(status, message, code=code, body=body)


class SandboxNotRunningError(ApiError):
    """HTTP 409: sandbox is not running or not placed on the targeted worker."""


class ExecLimitError(ApiError):
    """HTTP 413: exec input or output exceeded the API or warden size limit."""


class ExecFailedError(ApiError):
    """HTTP 422 `exec_failed`: guest could not start the exec command."""


class ExecBusyError(ApiError):
    """HTTP 503 `exec_busy`: worker or warden exec slots are temporarily saturated."""

    def __init__(
        self,
        status: int,
        message: str,
        *,
        code: str | None = None,
        body: str | None = None,
        retry_after_s: int | None = None,
    ) -> None:
        super().__init__(status, message, code=code, body=body, retry_after_s=retry_after_s)


class DataError(RvisorError):
    """Error returned by the rvisor data service (`RVDT` v2 binary protocol)."""

    def __init__(
        self,
        status_code: int,
        message: str = "",
        *,
        status_name: str | None = None,
    ) -> None:
        self.status_code = int(status_code)
        self.message = str(message)
        self.status_name = status_name
        detail = f"RVDT status {self.status_code}"
        if status_name:
            detail += f" ({status_name})"
        if self.message:
            detail += f": {self.message}"
        super().__init__(detail)


class DataTimeoutError(DataError, RvisorTimeoutError):
    """Data service operation timed out (`RVDT` status 16)."""

    def __init__(self, message: str = "operation timed out", *, status_code: int = 16) -> None:
        super().__init__(status_code, message, status_name="Timeout")


class NotLeaderError(DataError):
    """Server is not the leader for the target object/group (`RVDT` status 18)."""

    def __init__(
        self,
        leader_addr: str,
        message: str = "",
        *,
        status_code: int = 18,
    ) -> None:
        self.leader_addr = str(leader_addr)
        detail = message or f"not leader (leader={self.leader_addr})"
        super().__init__(status_code, detail, status_name="NotLeader")


class DrainingError(DataError):
    """Server is shutting down and did not apply the request (`RVDT` status 20).

    The request was not executed and is safe to retry against another node,
    including non-idempotent mutations.
    """

    def __init__(
        self,
        message: str = "server is shutting down",
        *,
        status_code: int = 20,
    ) -> None:
        super().__init__(status_code, message, status_name="Draining")


class RingLaggedError(DataError):
    """Ring reader cursor fell behind `earliest_seq` (`RVDT` status 6)."""

    def __init__(
        self,
        requested_seq: int,
        earliest_seq: int,
        tail_seq: int,
        message: str = "",
        *,
        status_code: int = 6,
    ) -> None:
        self.requested_seq = int(requested_seq)
        self.earliest_seq = int(earliest_seq)
        self.tail_seq = int(tail_seq)
        detail = (
            message
            or f"ring cursor {self.requested_seq} lagged behind earliest_seq={self.earliest_seq} (tail={self.tail_seq})"
        )
        super().__init__(status_code, detail, status_name="RingLagged")


class LockError(DataError):
    """Base error for distributed lock / lease operations."""


class LockContendedError(LockError):
    """Lock was not acquired (`RVDT` status 7).

    Either it is held in a conflicting mode, which for a `Lock` or a write lock includes a hold
    by the caller, or a writer is waiting on an `RWLock` and a read lock gives way to it; in the
    second case `current_token` is 0 when nobody holds the lock.
    """

    def __init__(
        self,
        current_token: int,
        expires_at_ms: int,
        message: str = "",
        *,
        status_code: int = 7,
    ) -> None:
        self.current_token = int(current_token)
        self.expires_at_ms = int(expires_at_ms)
        detail = (
            message
            or f"lock contended (current_token={self.current_token}, expires_at_ms={self.expires_at_ms})"
        )
        super().__init__(status_code, detail, status_name="LockContended")


class LockExpiredError(LockError):
    """Lock lease expired (`RVDT` status 8)."""

    def __init__(
        self,
        expired_at_ms: int,
        last_token: int,
        message: str = "",
        *,
        status_code: int = 8,
    ) -> None:
        self.expired_at_ms = int(expired_at_ms)
        self.last_token = int(last_token)
        detail = (
            message
            or f"lock expired at {self.expired_at_ms} ms (last_token={self.last_token})"
        )
        super().__init__(status_code, detail, status_name="LockExpired")


class LockTakenError(LockError):
    """Lock lease was taken over by another holder (`RVDT` status 9)."""

    def __init__(
        self,
        current_token: int,
        current_holder: str,
        message: str = "",
        *,
        status_code: int = 9,
    ) -> None:
        self.current_token = int(current_token)
        self.current_holder = str(current_holder)
        detail = (
            message
            or f"lock taken by {self.current_holder!r} (current_token={self.current_token})"
        )
        super().__init__(status_code, detail, status_name="LockTaken")


class LockNotHeldError(LockError):
    """Lock is not held by this holder/token (`RVDT` status 10)."""

    def __init__(self, message: str = "lock not held", *, status_code: int = 10) -> None:
        super().__init__(status_code, message, status_name="LockNotHeld")


class FutureResolvedError(DataError):
    """Future has already been resolved (`RVDT` status 11)."""

    def __init__(self, message: str = "future already resolved", *, status_code: int = 11) -> None:
        super().__init__(status_code, message, status_name="FutureAlreadyResolved")


class FutureError(DataError):
    """Future resolved with an application error."""

    def __init__(
        self,
        message: str = "",
        *,
        error_code: int = 1,
        payload: bytes = b"",
    ) -> None:
        self.error_code = int(error_code)
        self.payload = payload
        super().__init__(status_code=0, message=message or f"future error (code={self.error_code})", status_name="FutureError")


class CasMismatchError(DataError):
    """Compare-and-set precondition did not match (`RVDT` status 13)."""

    def __init__(self, message: str = "compare-and-set mismatch", *, status_code: int = 13) -> None:
        super().__init__(status_code, message, status_name="CasMismatch")


class BoundViolationError(DataError):
    """Counter update violated configured min/max bounds (`RVDT` status 14)."""

    def __init__(
        self,
        current_value: int,
        min_value: int | None,
        max_value: int | None,
        message: str = "",
        *,
        status_code: int = 14,
    ) -> None:
        self.current_value = int(current_value)
        self.min_value = None if min_value is None else int(min_value)
        self.max_value = None if max_value is None else int(max_value)
        detail = (
            message
            or f"counter bound violated (current={self.current_value}, min={self.min_value}, max={self.max_value})"
        )
        super().__init__(status_code, detail, status_name="BoundViolated")


class TxConflictError(DataError):
    """Optimistic Dict transaction failed due to version conflict (`RVDT` status 15)."""

    def __init__(self, message: str = "transaction conflict", *, status_code: int = 15) -> None:
        super().__init__(status_code, message, status_name="TxConflict")
