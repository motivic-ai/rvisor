import { fmtNum } from '../format';
import type { WorkersResponse } from '../types';

export interface WorkersViewProps {
  visible: boolean;
  data: WorkersResponse | null;
  forbidden: boolean;
}

export function WorkersView({ visible, data, forbidden }: WorkersViewProps) {
  let content;
  if (forbidden) {
    content = (
      <div className="notice-box">
        <div className="notice-title">Workers unavailable</div>
        <div className="notice-desc">
          GET /internal/v1/workers returned 403/404. Worker listing is only available on the
          internal control-plane listener with an admin API key.
        </div>
      </div>
    );
  } else if (!data) {
    content = <div className="notice-box">Loading workers…</div>;
  } else if (!Array.isArray(data.workers) || data.workers.length === 0) {
    content = <div className="notice-box">No workers reported.</div>;
  } else {
    const workers = data.workers;
    const hasMembershipCols = workers.some(
      (w) => w.region_id !== undefined || w.az_id !== undefined,
    );
    const hasIdentity = workers.some((w) => Boolean(w.identity));

    content = (
      <table className="data-table">
        <thead>
          <tr>
            <th className="num">Worker ID</th>
            <th>State</th>
            <th>Arch</th>
            {hasMembershipCols && <th>Region / AZ</th>}
            <th>Endpoint</th>
            <th className="num">Active</th>
            <th className="num">CPU avail / total (m)</th>
            <th className="num">Mem avail / total (MiB)</th>
            <th>Reclaimable</th>
            <th className="num">Lease term</th>
            {hasIdentity && <th>Identity</th>}
          </tr>
        </thead>
        <tbody>
          {workers.map((w) => {
            const loc = [w.region_id, w.az_id].filter(Boolean).join(' / ') || '—';
            return (
              <tr key={w.worker_id}>
                <td className="num">{w.worker_id}</td>
                <td>
                  <span className="state-badge">
                    <span className={`state-dot state-${w.state}`} aria-hidden="true" />
                    <span className={`state-text-${w.state}`}>{w.state}</span>
                  </span>
                </td>
                <td>{w.arch || '—'}</td>
                {hasMembershipCols && <td>{loc}</td>}
                <td className="num">{w.endpoint || '—'}</td>
                <td className="num">{fmtNum(w.active_jobs)}</td>
                <td className="num">
                  {`${fmtNum(w.cpu_millis_available)} / ${fmtNum(w.cpu_millis_total)}`}
                </td>
                <td className="num">
                  {`${fmtNum(w.memory_mib_available)} / ${fmtNum(w.memory_mib_total)}`}
                </td>
                <td>{w.reclaimable ? 'yes' : 'no'}</td>
                <td className="num">{fmtNum(w.lease_term)}</td>
                {hasIdentity && <td>{w.identity || '—'}</td>}
              </tr>
            );
          })}
        </tbody>
      </table>
    );
  }

  return (
    <section id="view-workers" className="view view-panel" aria-label="Workers" hidden={!visible}>
      <div id="workers-content" className="panel-scroll">
        {content}
      </div>
    </section>
  );
}
