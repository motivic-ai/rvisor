"""rvisor Python SDK (`from rvisor import rvisor`)."""

from __future__ import annotations

from .client import Client, generate_request_id, resolve_api_key, resolve_api_url
from .errors import (
    ApiError,
    ConfigurationError,
    NotFoundError,
    RvisorError,
    TimeoutError,
    TransportError,
    UnsupportedOperationError,
)
from .sdk import App, Image, Sandbox, reset_default_client, rvisor
from .types import (
    CreateMode,
    ExecResult,
    ExitReason,
    HealthStatus,
    JobTier,
    PreemptionOutcome,
    SandboxExit,
    SandboxInfo,
    Snapshot,
    SnapshotMode,
    TerminateOutcome,
    TerminateResponse,
    WorkerInfo,
)

__version__ = "0.1.0"

__all__ = [
    "__version__",
    "rvisor",
    "App",
    "Sandbox",
    "Image",
    "Snapshot",
    "ExecResult",
    "Client",
    "JobTier",
    "PreemptionOutcome",
    "CreateMode",
    "SnapshotMode",
    "TerminateOutcome",
    "ExitReason",
    "SandboxInfo",
    "SandboxExit",
    "WorkerInfo",
    "TerminateResponse",
    "HealthStatus",
    "RvisorError",
    "ConfigurationError",
    "TransportError",
    "ApiError",
    "NotFoundError",
    "UnsupportedOperationError",
    "TimeoutError",
    "generate_request_id",
    "resolve_api_url",
    "resolve_api_key",
    "reset_default_client",
]
