import type {
  BillingLedgerResponse,
  BillingUsageSummary,
  UsageQueryResponse,
} from '@rvisor/sdk';
import { formatBytes, formatMicrosUsd, formatTimeShort } from '../../utils/format';

interface BillingViewProps {
  billingUsage: BillingUsageSummary | null;
  ledger: BillingLedgerResponse | null;
  usage: UsageQueryResponse | null;
}

export function BillingView({ billingUsage, ledger, usage }: BillingViewProps) {
  const buckets = usage?.buckets ?? [];
  const maxCpuSec = Math.max(1, ...buckets.map((b) => b.alloc_cpu_core_sec));

  return (
    <div className="flex-col" style={{ gap: 16 }}>
      <div className="grid-4">
        <div className="kpi-card">
          <span className="kpi-label">DictDebit Credit Balance</span>
          <span className="kpi-value" style={{ color: 'var(--opal-cyan)' }}>
            {billingUsage?.credit_balance_micros !== undefined
              ? formatMicrosUsd(billingUsage.credit_balance_micros)
              : '—'}
          </span>
          <span className="kpi-meta">project {billingUsage?.project_id ?? '—'}</span>
        </div>

        <div className="kpi-card">
          <span className="kpi-label">Period Spend</span>
          <span className="kpi-value">
            {billingUsage ? formatMicrosUsd(billingUsage.total_cost_micros) : '—'}
          </span>
          <span className="kpi-meta">
            GPU {billingUsage ? (billingUsage.gpu_ms / 3_600_000).toFixed(1) : '0.0'} hr
          </span>
        </div>

        <div className="kpi-card">
          <span className="kpi-label">Compute Hours</span>
          <span className="kpi-value">
            {billingUsage ? (billingUsage.cpu_ms / 3_600_000).toFixed(1) : '0.0'}h
          </span>
          <span className="kpi-meta">
            storage {billingUsage?.storage_gib_hours ?? 0} GiB·hr
          </span>
        </div>

        <div className="kpi-card">
          <span className="kpi-label">Egress Volume</span>
          <span className="kpi-value">
            {billingUsage ? formatBytes(billingUsage.egress_bytes) : '0 B'}
          </span>
          <span className="kpi-meta">
            cache hits {usage?.hot_cache_hits ?? 0}
          </span>
        </div>
      </div>

      <div className="card">
        <div className="flex-between">
          <div>
            <h2 className="card-title">Hourly Allocated vs Observed CPU (core-sec)</h2>
            <p className="card-subtitle">GET /v1/usage bucket rollup</p>
          </div>
          <span className="badge mono">
            obs {Math.round(usage?.totals.obs_cpu_core_sec ?? 0)} / alloc {Math.round(usage?.totals.alloc_cpu_core_sec ?? 0)} core-s
          </span>
        </div>

        {buckets.length === 0 ? (
          <div className="empty-state">No hourly usage buckets available.</div>
        ) : (
          <div
            style={{
              display: 'grid',
              gridTemplateColumns: `repeat(${buckets.length}, minmax(0, 1fr))`,
              gap: 6,
              alignItems: 'end',
              height: 120,
              paddingTop: 12,
            }}
          >
            {buckets.map((b) => {
              const allocH = Math.max(8, Math.round((b.alloc_cpu_core_sec / maxCpuSec) * 96));
              const obsH = Math.max(4, Math.round((b.obs_cpu_core_sec / maxCpuSec) * 96));
              return (
                <div
                  key={b.hour_start_unix_ms}
                  className="flex-col"
                  style={{ alignItems: 'center', gap: 4 }}
                  title={`${formatTimeShort(b.hour_start_unix_ms)} — alloc ${b.alloc_cpu_core_sec}, obs ${b.obs_cpu_core_sec}`}
                >
                  <div
                    style={{
                      width: '100%',
                      height: 96,
                      display: 'flex',
                      alignItems: 'flex-end',
                      justifyContent: 'center',
                      gap: 2,
                    }}
                  >
                    <div
                      style={{
                        width: '42%',
                        height: allocH,
                        background: 'rgba(196, 181, 253, 0.35)',
                        borderRadius: '3px 3px 0 0',
                      }}
                    />
                    <div
                      style={{
                        width: '42%',
                        height: obsH,
                        background: '#67E8F9',
                        borderRadius: '3px 3px 0 0',
                      }}
                    />
                  </div>
                  <span className="mono text-muted" style={{ fontSize: 10 }}>
                    {formatTimeShort(b.hour_start_unix_ms).slice(0, 5)}
                  </span>
                </div>
              );
            })}
          </div>
        )}
      </div>

      <section className="flex-col" style={{ gap: 8 }}>
        <div className="flex-between">
          <h2 className="card-title">Billing Ledger</h2>
          <span className="badge mono">{ledger?.items.length ?? 0} entries</span>
        </div>

        <div className="data-table-wrap">
          <table className="data-table">
            <thead>
              <tr>
                <th>Entry ID</th>
                <th>Job ID</th>
                <th>Resource</th>
                <th>Quantity</th>
                <th>Amount</th>
                <th>Timestamp (UTC)</th>
              </tr>
            </thead>
            <tbody>
              {!ledger || ledger.items.length === 0 ? (
                <tr>
                  <td colSpan={6} className="text-muted">No ledger debits recorded.</td>
                </tr>
              ) : (
                ledger.items.map((item) => (
                  <tr key={item.id}>
                    <td className="mono">{item.id}</td>
                    <td className="mono text-secondary">{item.job_id ?? '—'}</td>
                    <td className="mono">{item.resource}</td>
                    <td className="mono text-secondary">{item.quantity} {item.unit}</td>
                    <td className="mono" style={{ color: 'var(--opal-pink)' }}>
                      {formatMicrosUsd(item.amount_micros)}
                    </td>
                    <td className="mono text-muted">{formatTimeShort(item.timestamp_unix_ms)}</td>
                  </tr>
                ))
              )}
            </tbody>
          </table>
        </div>
      </section>
    </div>
  );
}
