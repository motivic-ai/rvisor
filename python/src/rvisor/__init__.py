"""rvisor Python SDK (`import rvisor`)."""

from __future__ import annotations

from . import admin
from .billing import (
    Billing,
    BillingDebitEntry,
    BillingLedgerResponse,
    BillingUsageSummary,
)
from .buckets import BucketMountMode, BucketProvider, CloudBucketMount
from .client import Client
from .secrets import (
    Secret,
    SecretListResponse,
    SecretMetadata,
    SecretMount,
    SecretMountMode,
    SecretSubstitutionScope,
)
from .compute import (
    Cron,
    Function,
    RetryPolicy,
    Server,
    Workflow,
)
from .data import (
    Counter,
    Dict,
    Future,
    LeaseHandle,
    Lock,
    Queue,
    RLock,
    RWLock,
    Ring,
)
from .data_client import DataClient
from .desktop import DesktopSandbox
from .exec_handle import ExecHandle
from .fs import SandboxFs
from .groups import JobGroup
from .errors import (
    ApiError,
    DataError,
    LockError,
    NotFoundError,
    RvisorError,
    RvisorTimeoutError,
    TransportError,
)
from .replica import batched
from .sdk import App, Image, Sandbox, Tunnel
from .types import ExecResult, Snapshot

__version__ = "0.1.0"

__all__ = [
    # Core
    "__version__",
    "App",
    "Sandbox",
    "Image",
    "Snapshot",
    "Tunnel",
    "ExecResult",
    # Compute
    "Cron",
    "RetryPolicy",
    "Function",
    "batched",
    "Workflow",
    "Server",
    # Data
    "Dict",
    "Queue",
    "Ring",
    "Counter",
    "Lock",
    "RLock",
    "RWLock",
    "Future",
    "LeaseHandle",
    # Low-level & subpackages
    "Client",
    "DataClient",
    "admin",
    # Key errors
    "RvisorError",
    "ApiError",
    "NotFoundError",
    "RvisorTimeoutError",
    "TransportError",
    "DataError",
    "LockError",
]
