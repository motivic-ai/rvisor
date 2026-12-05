"""Tenant billing usage summary and debit ledger (`#2903`)."""

from __future__ import annotations

from dataclasses import dataclass
import math
from typing import Any, Mapping, TYPE_CHECKING

if TYPE_CHECKING:
    from .client import Client


def validate_billing_time_range(
    start_unix_ms: int | None,
    end_unix_ms: int | None,
) -> None:
    if start_unix_ms is not None and (
        isinstance(start_unix_ms, bool) or not isinstance(start_unix_ms, int) or start_unix_ms < 0
    ):
        raise ValueError(f"start_unix_ms must be a non-negative integer, got {start_unix_ms!r}")
    if end_unix_ms is not None and (
        isinstance(end_unix_ms, bool) or not isinstance(end_unix_ms, int) or end_unix_ms < 0
    ):
        raise ValueError(f"end_unix_ms must be a non-negative integer, got {end_unix_ms!r}")
    if start_unix_ms is not None and end_unix_ms is not None and start_unix_ms > end_unix_ms:
        raise ValueError(
            f"start_unix_ms ({start_unix_ms}) must be <= end_unix_ms ({end_unix_ms})"
        )


def _req_uint(data: Mapping[str, Any], key: str, model: str) -> int:
    val = data.get(key)
    if isinstance(val, bool) or not isinstance(val, int) or val < 0:
        raise ValueError(f"missing or invalid {key!r} in {model}")
    return val


def _req_int(data: Mapping[str, Any], key: str, model: str) -> int:
    val = data.get(key)
    if isinstance(val, bool) or not isinstance(val, int):
        raise ValueError(f"missing or invalid {key!r} in {model}")
    return val


def _req_float(data: Mapping[str, Any], key: str, model: str) -> float:
    val = data.get(key)
    if isinstance(val, bool) or not isinstance(val, (int, float)) or not math.isfinite(float(val)):
        raise ValueError(f"missing or invalid {key!r} in {model}")
    return float(val)


@dataclass(frozen=True)
class BillingUsageSummary:
    """Aggregated tenant billing usage returned by `GET /v1/billing/usage`."""

    tenant_id: str
    period_start_unix_ms: int
    period_end_unix_ms: int
    cpu_ms: int
    memory_mib_ms: int
    gpu_ms: int
    egress_bytes: int
    storage_gib_hours: float
    total_cost_micros: int
    credit_balance_micros: int | None = None

    @classmethod
    def from_dict(cls, data: Mapping[str, Any]) -> BillingUsageSummary:
        tenant_id = data.get("tenant_id")
        if not isinstance(tenant_id, str) or not tenant_id:
            raise ValueError("missing or invalid 'tenant_id' in BillingUsageSummary")
        raw_bal = data.get("credit_balance_micros")
        if raw_bal is None:
            bal: int | None = None
        elif isinstance(raw_bal, bool) or not isinstance(raw_bal, int):
            raise ValueError("invalid 'credit_balance_micros' in BillingUsageSummary")
        else:
            bal = raw_bal
        return cls(
            tenant_id=tenant_id,
            period_start_unix_ms=_req_uint(data, "period_start_unix_ms", "BillingUsageSummary"),
            period_end_unix_ms=_req_uint(data, "period_end_unix_ms", "BillingUsageSummary"),
            cpu_ms=_req_uint(data, "cpu_ms", "BillingUsageSummary"),
            memory_mib_ms=_req_uint(data, "memory_mib_ms", "BillingUsageSummary"),
            gpu_ms=_req_uint(data, "gpu_ms", "BillingUsageSummary"),
            egress_bytes=_req_uint(data, "egress_bytes", "BillingUsageSummary"),
            storage_gib_hours=_req_float(data, "storage_gib_hours", "BillingUsageSummary"),
            total_cost_micros=_req_uint(data, "total_cost_micros", "BillingUsageSummary"),
            credit_balance_micros=bal,
        )

    def to_dict(self) -> dict[str, Any]:
        out: dict[str, Any] = {
            "tenant_id": self.tenant_id,
            "period_start_unix_ms": self.period_start_unix_ms,
            "period_end_unix_ms": self.period_end_unix_ms,
            "cpu_ms": self.cpu_ms,
            "memory_mib_ms": self.memory_mib_ms,
            "gpu_ms": self.gpu_ms,
            "egress_bytes": self.egress_bytes,
            "storage_gib_hours": self.storage_gib_hours,
            "total_cost_micros": self.total_cost_micros,
        }
        if self.credit_balance_micros is not None:
            out["credit_balance_micros"] = self.credit_balance_micros
        return out


@dataclass(frozen=True)
class BillingDebitEntry:
    """One debit entry in the billing ledger (`GET /v1/billing/ledger`)."""

    id: str
    resource: str
    quantity: float
    unit: str
    amount_micros: int
    timestamp_unix_ms: int
    job_id: str | None = None

    @classmethod
    def from_dict(cls, data: Mapping[str, Any]) -> BillingDebitEntry:
        entry_id = data.get("id")
        resource = data.get("resource")
        unit = data.get("unit")
        if not isinstance(entry_id, str) or not entry_id:
            raise ValueError("missing or invalid 'id' in BillingDebitEntry")
        if not isinstance(resource, str) or not resource:
            raise ValueError("missing or invalid 'resource' in BillingDebitEntry")
        if not isinstance(unit, str) or not unit:
            raise ValueError("missing or invalid 'unit' in BillingDebitEntry")
        raw_job_id = data.get("job_id")
        return cls(
            id=entry_id,
            job_id=str(raw_job_id) if raw_job_id is not None else None,
            resource=resource,
            quantity=_req_float(data, "quantity", "BillingDebitEntry"),
            unit=unit,
            amount_micros=_req_int(data, "amount_micros", "BillingDebitEntry"),
            timestamp_unix_ms=_req_uint(data, "timestamp_unix_ms", "BillingDebitEntry"),
        )

    def to_dict(self) -> dict[str, Any]:
        out: dict[str, Any] = {
            "id": self.id,
            "resource": self.resource,
            "quantity": self.quantity,
            "unit": self.unit,
            "amount_micros": self.amount_micros,
            "timestamp_unix_ms": self.timestamp_unix_ms,
        }
        if self.job_id is not None:
            out["job_id"] = self.job_id
        return out


@dataclass(frozen=True)
class BillingLedgerResponse:
    """Paginated response from `GET /v1/billing/ledger`."""

    items: tuple[BillingDebitEntry, ...]
    next_cursor: str | None = None

    @classmethod
    def from_dict(cls, data: Mapping[str, Any]) -> BillingLedgerResponse:
        raw_items = data.get("items")
        if not isinstance(raw_items, list):
            raise ValueError("missing 'items' list in BillingLedgerResponse")
        items = tuple(BillingDebitEntry.from_dict(item) for item in raw_items)
        raw_cursor = data.get("next_cursor")
        return cls(
            items=items,
            next_cursor=str(raw_cursor) if raw_cursor is not None else None,
        )

    def to_dict(self) -> dict[str, Any]:
        out: dict[str, Any] = {"items": [item.to_dict() for item in self.items]}
        if self.next_cursor is not None:
            out["next_cursor"] = self.next_cursor
        return out


class Billing:
    """Ergonomic helper for tenant billing usage and debit ledger queries."""

    @staticmethod
    def usage(
        *,
        start_unix_ms: int | None = None,
        end_unix_ms: int | None = None,
        client: Client | None = None,
    ) -> BillingUsageSummary:
        from .sdk import _get_default_client

        c = _get_default_client(client=client)
        return c.billing_usage(start_unix_ms=start_unix_ms, end_unix_ms=end_unix_ms)

    @staticmethod
    def ledger(
        *,
        cursor: str | None = None,
        limit: int | None = None,
        start_unix_ms: int | None = None,
        end_unix_ms: int | None = None,
        client: Client | None = None,
    ) -> BillingLedgerResponse:
        from .sdk import _get_default_client

        c = _get_default_client(client=client)
        return c.billing_ledger(
            cursor=cursor,
            limit=limit,
            start_unix_ms=start_unix_ms,
            end_unix_ms=end_unix_ms,
        )
