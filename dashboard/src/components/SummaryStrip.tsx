import { fmtNum } from '../format';
import type { QuotasResponse, SandboxSummary, ViewName, WorkersResponse } from '../types';

export interface SummaryStripProps {
  view: ViewName;
  sandboxSummary: SandboxSummary;
  workersData: WorkersResponse | null;
  workersForbidden: boolean;
  quotasData: QuotasResponse | null;
}

interface SummaryCell {
  label: string;
  value: string;
  accent?: string;
}

function buildCells(props: SummaryStripProps): SummaryCell[] {
  if (props.view === 'sandboxes') {
    const s = props.sandboxSummary;
    return [
      { label: 'Total', value: fmtNum(s.total) },
      { label: 'Running', value: fmtNum(s.running), accent: 'running' },
      { label: 'Pending', value: fmtNum(s.pending), accent: 'pending' },
      { label: 'Placed', value: fmtNum(s.placed), accent: 'placed' },
      { label: 'Exited', value: fmtNum(s.exited), accent: 'exited' },
      { label: 'Shards', value: fmtNum(s.shard_count) },
    ];
  }

  if (props.view === 'workers') {
    if (props.workersForbidden) {
      return [{ label: 'Workers', value: 'Not permitted' }];
    }
    const summary = props.workersData?.summary;
    if (!summary) {
      return [{ label: 'Workers', value: '—' }];
    }
    return [
      { label: 'Workers', value: fmtNum(summary.total) },
      { label: 'Ready', value: fmtNum(summary.ready), accent: 'ready' },
      { label: 'Draining', value: fmtNum(summary.draining), accent: 'draining' },
      { label: 'Reclaimable', value: fmtNum(summary.reclaimable) },
    ];
  }

  const quotas = props.quotasData?.quotas;
  if (!Array.isArray(quotas)) {
    return [{ label: 'Tenants', value: '—' }];
  }
  let activeJobs = 0;
  let activeMem = 0;
  for (const q of quotas) {
    for (const tier of ['on_demand', 'spot', 'batch'] as const) {
      const usage = q[tier];
      if (usage) {
        activeJobs += Number(usage.active_jobs) || 0;
        activeMem += Number(usage.active_memory_mib) || 0;
      }
    }
  }
  return [
    { label: 'Tenants', value: fmtNum(quotas.length) },
    { label: 'Active jobs', value: fmtNum(activeJobs), accent: 'running' },
    { label: 'Active memory (MiB)', value: fmtNum(activeMem), accent: 'placed' },
  ];
}

export function SummaryStrip(props: SummaryStripProps) {
  const cells = buildCells(props);
  return (
    <section id="summary-strip" className="summary-strip" aria-label="Summary">
      {cells.map((item) => (
        <div
          key={item.label}
          className={`summary-cell${item.accent ? ` accent-${item.accent}` : ''}`}
        >
          <span className="summary-label">{item.label}</span>
          <span className="summary-value num">{item.value}</span>
        </div>
      ))}
    </section>
  );
}
