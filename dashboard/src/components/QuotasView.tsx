import { fmtNum } from '../format';
import type { QuotasResponse } from '../types';

export interface QuotasViewProps {
  visible: boolean;
  data: QuotasResponse | null;
}

const TIERS = [
  ['on_demand', 'on-demand'],
  ['spot', 'spot'],
  ['batch', 'batch'],
] as const;

export function QuotasView({ visible, data }: QuotasViewProps) {
  let content;
  if (!data) {
    content = <div className="notice-box">Loading quotas…</div>;
  } else if (!Array.isArray(data.quotas) || data.quotas.length === 0) {
    content = <div className="notice-box">No tenant quotas returned.</div>;
  } else {
    content = data.quotas.map((q) => {
      const hasShardInfo = TIERS.some(([tierKey]) => {
        const u = q[tierKey];
        return Boolean(
          u &&
            (u.per_shard !== undefined ||
              u.per_shard_max_concurrent_jobs !== undefined ||
              u.per_shard_max_memory_mib !== undefined),
        );
      });
      const title = q.workspace_id
        ? `${q.workspace_id} · ${q.name || ''}`
        : `Tenant ${q.tenant_id ?? ''} · ${q.name || ''}`;
      return (
        <div key={q.workspace_id ?? q.tenant_id} className="quota-card">
          <div className="quota-card-head">
            <span className="quota-tenant num">{title}</span>
            <div className="quota-tags num">
              {q.quota_mode !== undefined && <span>{`mode: ${q.quota_mode}`}</span>}
              <span>{`enabled: ${q.enabled ? 'true' : 'false'}`}</span>
              {q.shard_count !== undefined && <span>{`shards: ${q.shard_count}`}</span>}
              {q.home_shard !== undefined && q.home_shard !== null && (
                <span>{`home_shard: ${q.home_shard}`}</span>
              )}
            </div>
          </div>
          <div className="quota-card-body">
            <table className="data-table quota-table">
              <thead>
                <tr>
                  <th>Tier</th>
                  <th className="num">Active / max jobs</th>
                  <th className="num">Active / max mem (MiB)</th>
                  {hasShardInfo && <th className="num">Per-shard max jobs</th>}
                  {hasShardInfo && <th className="num">Per-shard max mem (MiB)</th>}
                  <th className="num">Create rate / burst</th>
                  {hasShardInfo && <th>Per-shard active jobs</th>}
                </tr>
              </thead>
              <tbody>
                {TIERS.map(([tierKey, label]) => {
                  const u = q[tierKey];
                  if (!u) return null;
                  const cfg = u.configured || {};
                  const shardText = u.per_shard
                    ? Object.entries(u.per_shard)
                        .sort((a, b) => Number(a[0]) - Number(b[0]))
                        .map(([sid, sv]) => `s${sid}:${sv.active_jobs}`)
                        .join('  ')
                    : '—';
                  return (
                    <tr key={tierKey}>
                      <td>{label}</td>
                      <td className="num">
                        {`${fmtNum(u.active_jobs)} / ${fmtNum(cfg.max_concurrent_jobs)}`}
                      </td>
                      <td className="num">
                        {`${fmtNum(u.active_memory_mib)} / ${fmtNum(cfg.max_memory_mib)}`}
                      </td>
                      {hasShardInfo && (
                        <td className="num">{fmtNum(u.per_shard_max_concurrent_jobs)}</td>
                      )}
                      {hasShardInfo && (
                        <td className="num">{fmtNum(u.per_shard_max_memory_mib)}</td>
                      )}
                      <td className="num">
                        {`${fmtNum(cfg.max_create_rate_per_sec)}/s · ${fmtNum(cfg.burst)}`}
                      </td>
                      {hasShardInfo && <td className="num-left">{shardText || '—'}</td>}
                    </tr>
                  );
                })}
              </tbody>
            </table>
          </div>
        </div>
      );
    });
  }

  return (
    <section id="view-quotas" className="view view-panel" aria-label="Quotas" hidden={!visible}>
      <div id="quotas-content" className="panel-scroll">
        {content}
      </div>
    </section>
  );
}
