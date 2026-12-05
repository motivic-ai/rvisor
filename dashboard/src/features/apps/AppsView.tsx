import { useState } from 'react';
import type { FunctionPool } from '@rvisor/sdk';
import type { DashboardApi } from '../../api/types';

interface AppsViewProps {
  api: DashboardApi;
  functions: FunctionPool[];
  onRefresh: () => void;
}

export function AppsView({ api, functions, onRefresh }: AppsViewProps) {
  const [busyName, setBusyName] = useState<string | null>(null);
  const [notice, setNotice] = useState<string | null>(null);

  const variantFunctions = functions.filter(
    (fn) => (fn.variants && fn.variants.length > 0) || (fn.variant_rules && fn.variant_rules.length > 0),
  );

  const handleScale = async (fn: FunctionPool, delta: number) => {
    const nextMin = Math.max(0, fn.min_replicas + delta);
    const nextMax = Math.max(nextMin, fn.max_replicas);
    setBusyName(fn.name);
    setNotice(null);
    try {
      await api.scaleFunction(fn.name, nextMin, nextMax);
      setNotice(`Scaled ${fn.name} min_replicas=${nextMin} max_replicas=${nextMax}`);
      onRefresh();
    } catch (err) {
      setNotice(err instanceof Error ? err.message : 'Scale failed');
    } finally {
      setBusyName(null);
    }
  };

  return (
    <div className="flex-col" style={{ gap: 16 }}>
      {notice && <div className="notice-bar">{notice}</div>}

      <section className="flex-col" style={{ gap: 10 }}>
        <div className="flex-between">
          <h2 className="card-title">Function Warm Pools</h2>
          <span className="badge mono">{functions.length} pools</span>
        </div>

        <div className="grid-2">
          {functions.length === 0 ? (
            <div className="empty-state">No function pools registered.</div>
          ) : (
            functions.map((fn) => {
              const capacity = Math.max(1, fn.max_replicas);
              const activePct = Math.min(100, Math.round((fn.active_replicas / capacity) * 100));
              const warmPct = Math.min(100 - activePct, Math.round((fn.min_replicas / capacity) * 100));
              return (
                <div key={fn.name} className="card">
                  <div className="flex-between">
                    <div>
                      <h3 className="card-title mono">{fn.name}</h3>
                      <span className="mono text-muted" style={{ fontSize: 11 }}>
                        rev {fn.revision} · {fn.image}
                      </span>
                    </div>
                    <span className="badge badge-running mono">
                      {fn.active_replicas} / {fn.max_replicas}
                    </span>
                  </div>

                  <div className="flex-between mono text-secondary" style={{ fontSize: 11 }}>
                    <span>desired min {fn.min_replicas}</span>
                    <span>ready {fn.active_replicas}</span>
                    <span>concurrency {fn.concurrency}</span>
                  </div>

                  <div className="bar-track" aria-label={`Pool occupancy for ${fn.name}`}>
                    <div className="bar-fill-cyan" style={{ width: `${activePct}%` }} />
                    <div className="bar-fill-violet" style={{ width: `${warmPct}%` }} />
                  </div>

                  <div className="flex-between" style={{ marginTop: 2 }}>
                    <span className="mono text-muted" style={{ fontSize: 11 }}>
                      init_snapshot: {fn.init_snapshot_id ?? 'none'}
                    </span>
                    <div className="row-actions">
                      <button
                        type="button"
                        className="btn btn-sm"
                        disabled={busyName === fn.name || fn.min_replicas <= 0}
                        onClick={() => void handleScale(fn, -1)}
                        aria-label={`Scale down ${fn.name}`}
                      >
                        -1 Min
                      </button>
                      <button
                        type="button"
                        className="btn btn-sm"
                        disabled={busyName === fn.name}
                        onClick={() => void handleScale(fn, 1)}
                        aria-label={`Scale up ${fn.name}`}
                      >
                        +1 Min
                      </button>
                    </div>
                  </div>
                </div>
              );
            })
          )}
        </div>
      </section>

      <section className="flex-col" style={{ gap: 10 }}>
        <div className="flex-between">
          <h2 className="card-title">Function Variants & Routing</h2>
          <span className="badge mono">{variantFunctions.length} routed functions</span>
        </div>

        {variantFunctions.length === 0 ? (
          <div className="empty-state">No function variant routing rules configured.</div>
        ) : (
          variantFunctions.map((fn) => {
            const variants = fn.variants ?? [];
            const rules = fn.variant_rules ?? [];
            const totalPools = Math.max(1, variants.length);
            const colors = ['bar-fill-cyan', 'bar-fill-violet', 'bar-fill-pink', 'bar-fill-ice'];
            return (
              <div key={fn.name} className="card">
                <div className="flex-between" style={{ flexWrap: 'wrap', gap: 8 }}>
                  <div>
                    <h3 className="card-title mono">{fn.name}</h3>
                    <span className="mono text-muted" style={{ fontSize: 11 }}>
                      rev {fn.revision} · default={fn.default_variant ?? '—'} · base_snapshot={fn.base_snapshot_id ?? 'none'}
                    </span>
                  </div>
                  <span className="badge mono">{rules.length} routing rules</span>
                </div>

                <div>
                  <div className="flex-between text-secondary" style={{ fontSize: 11, marginBottom: 4 }}>
                    <span>variant_routing split</span>
                    <span className="mono">{variants.map((p) => p.variant).join(' / ')}</span>
                  </div>
                  <div className="bar-track" style={{ height: 8 }}>
                    {variants.map((pool, idx) => (
                      <div
                        key={pool.variant}
                        className={colors[idx % colors.length]}
                        style={{ width: `${Math.round(100 / totalPools)}%` }}
                        title={`${pool.variant} (${pool.gpu_kind ?? 'CPU'})`}
                      />
                    ))}
                  </div>
                </div>

                <div className="data-table-wrap">
                  <table className="data-table">
                    <thead>
                      <tr>
                        <th>Variant</th>
                        <th>GPU</th>
                        <th>Init Snapshot</th>
                        <th>Routing Rule</th>
                      </tr>
                    </thead>
                    <tbody>
                      {variants.map((pool) => {
                        const rule = rules.find((r) => r.variant === pool.variant);
                        const ruleText = rule
                          ? rule.kind === 'header_exact'
                            ? `${rule.header_name} == "${rule.value}"`
                            : rule.kind === 'path_prefix'
                              ? `path prefix ${rule.prefix}`
                              : rule.kind
                          : pool.variant === fn.default_variant
                            ? 'default fallback'
                            : '—';
                        return (
                          <tr key={pool.variant}>
                            <td className="mono">{pool.variant}</td>
                            <td className="mono">
                              {pool.gpu_kind ? (
                                <span className="badge badge-gpu">{pool.gpu_count}× {pool.gpu_kind}</span>
                              ) : (
                                'CPU'
                              )}
                            </td>
                            <td className="mono text-secondary">{pool.init_snapshot_id ?? 'disabled'}</td>
                            <td className="mono text-secondary">{ruleText}</td>
                          </tr>
                        );
                      })}
                    </tbody>
                  </table>
                </div>
              </div>
            );
          })
        )}
      </section>
    </div>
  );
}
