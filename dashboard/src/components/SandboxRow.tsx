import { memo } from 'react';
import { incrementRowRenders } from '../metrics';
import type { SandboxRecord } from '../store';

export function sandboxRowElementId(jobId: string): string {
  return `sandbox-row-${encodeURIComponent(jobId)}`;
}

export interface SandboxRowProps {
  item: SandboxRecord;
  rowIndex: number;
  start: number;
  isSelected: boolean;
  isFlashing: boolean;
}

export const SandboxRow = memo(function SandboxRow({
  item,
  rowIndex,
  start,
  isSelected,
  isFlashing,
}: SandboxRowProps) {
  incrementRowRenders();

  const hasTenant = item.tenant_id !== null && item.tenant_id !== undefined;
  const hasWorker = item.worker_id !== null && item.worker_id !== undefined;
  const hasAttempt = item.attempt !== null && item.attempt !== undefined;
  const hasEpoch = item.epoch !== null && item.epoch !== undefined;
  const hasEndpoint = Boolean(item.control_endpoint);
  const hasExit = Boolean(item.exit);

  let rowClass = 'vgrid-row vgrid-data-row';
  if (isSelected) rowClass += ' is-selected';
  if (isFlashing) rowClass += ' is-flashing';

  return (
    <div
      id={sandboxRowElementId(item.job_id)}
      className={rowClass}
      role="row"
      aria-rowindex={rowIndex + 2}
      aria-selected={isSelected ? 'true' : 'false'}
      data-job-id={item.job_id}
      style={{ transform: `translateY(${start}px)` }}
    >
      <div className="vgrid-cell col-id num" role="gridcell">
        {item.job_id}
      </div>
      <div className="vgrid-cell col-state" role="gridcell">
        <span className="state-badge">
          <span className={`state-dot state-${item.state}`} aria-hidden="true" />
          <span className={`state-text-${item.state}`}>{item.state}</span>
        </span>
      </div>
      <div className="vgrid-cell col-runtime" role="gridcell">
        {item.runtime || '—'}
      </div>
      <div className={`vgrid-cell col-tenant num${hasTenant ? '' : ' muted'}`} role="gridcell">
        {hasTenant ? String(item.tenant_id) : '—'}
      </div>
      <div className={`vgrid-cell col-worker num${hasWorker ? '' : ' muted'}`} role="gridcell">
        {hasWorker ? String(item.worker_id) : '—'}
      </div>
      <div className={`vgrid-cell col-attempt num${hasAttempt ? '' : ' muted'}`} role="gridcell">
        {hasAttempt ? String(item.attempt) : '—'}
      </div>
      <div className={`vgrid-cell col-epoch num${hasEpoch ? '' : ' muted'}`} role="gridcell">
        {hasEpoch ? String(item.epoch) : '—'}
      </div>
      <div className={`vgrid-cell col-endpoint num${hasEndpoint ? '' : ' muted'}`} role="gridcell">
        {hasEndpoint ? item.control_endpoint : '—'}
      </div>
      <div className={`vgrid-cell col-exit num${hasExit ? '' : ' muted'}`} role="gridcell">
        {item.exit ? `${item.exit.reason} (${item.exit.exit_code})` : '—'}
      </div>
    </div>
  );
});
