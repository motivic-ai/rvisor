"""Structured exceptions for the rvisor Python SDK."""

from __future__ import annotations


class RvisorError(Exception):
    """Base exception for all rvisor SDK errors."""


class ConfigurationError(RvisorError):
    """Invalid or missing SDK configuration (for example, `RVISOR_API_URL`)."""


class TransportError(RvisorError):
    """Network, socket, or HTTP protocol framing error."""


class ApiError(RvisorError):
    """Non-2xx HTTP response returned by the rvisor control plane."""

    def __init__(
        self,
        status: int,
        message: str,
        *,
        code: str | None = None,
        body: str | None = None,
    ) -> None:
        self.status = status
        self.code = code
        self.message = message
        self.body = body
        detail = f"HTTP {status}"
        if code:
            detail += f" ({code})"
        if message:
            detail += f": {message}"
        super().__init__(detail)


class NotFoundError(ApiError):
    """HTTP 404 Not Found error."""


class UnsupportedOperationError(ApiError):
    """HTTP 501 Not Implemented (for example, M2/M3 endpoint on a G1 server)."""


class TimeoutError(RvisorError):
    """Timed out waiting for a sandbox state transition or operation."""
