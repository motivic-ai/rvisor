import { useMemo, useState } from 'react';
import type { SandboxRecord } from '@rvisor/sdk';
import type { DashboardApi, WorkbenchTab } from '../../api/types';
import { formatRelativeAge } from '../../utils/format';
import { DesktopTab } from './DesktopTab';
import { FilesystemTab } from './FilesystemTab';
import { LineageTab } from './LineageTab';
import { LogsTab } from './LogsTab';
import { MetricsTab } from './MetricsTab';
import { TerminalTab } from './TerminalTab';

interface WorkbenchViewProps {
  api: DashboardApi;
  sandboxes: SandboxRecord[];
  selectedId: string | null;
  activeTab: WorkbenchTab;
  onSelectSandbox: (id: string) => void;
  onSelectTab: (tab: WorkbenchTab) => void;
  onRefresh: () => void;
}

const TABS: Array<{ id: WorkbenchTab; label: string }> = [
  { id: 'terminal', label: 'Terminal & Exec' },
  { id: 'logs', label: 'Logs' },
  { id: 'metrics', label: 'Metrics' },
  { id: 'filesystem', label: 'Filesystem' },
  { id: 'desktop', label: 'Desktop (noVNC)' },
  { id: 'lineage', label: 'Lineage & Snapshots' },
];

function stateBadgeClass(state: SandboxRecord['state']): string {
  if (state === 'running') return 'badge badge-running';
  if (state === 'stopped') return 'badge badge-stopped';
  if (state === 'exited') return 'badge badge-error';
  return 'badge';
}

export function WorkbenchView({
  api,
  sandboxes,
  selectedId,
  activeTab,
  onSelectSandbox,
  onSelectTab,
  onRefresh,
}: WorkbenchViewProps) {
  const [search, setSearch] = useState('');
  const [stateFilter, setStateFilter] = useState<'all' | SandboxRecord['state']>('all');
  const [actionBusy, setActionBusy] = useState(false);
  const [actionMsg, setActionMsg] = useState<string | null>(null);

  const filtered = useMemo(() => {
    const q = search.trim().toLowerCase();
    return sandboxes.filter((sb) => {
      if (stateFilter !== 'all' && sb.state !== stateFilter) return false;
      if (!q) return true;
      return (
        sb.id.toLowerCase().includes(q) ||
        (sb.name ?? '').toLowerCase().includes(q) ||
        sb.image.toLowerCase().includes(q)
      );
    });
  }, [sandboxes, search, stateFilter]);

  const selected =
    sandboxes.find((s) => s.id === selectedId) ?? filtered[0] ?? sandboxes[0] ?? null;

  const runAction = async (label: string, fn: () => Promise<unknown>) => {
    setActionBusy(true);
    setActionMsg(null);
    try {
      await fn();
      setActionMsg(label);
      onRefresh();
    } catch (err) {
      setActionMsg(err instanceof Error ? err.message : `${label} failed`);
    } finally {
      setActionBusy(false);
    }
  };

  return (
    <div className="workbench-grid">
      <section className="workbench-list" aria-label="Sandbox list">
        <div className="workbench-list-header">
          <input
            className="input mono"
            value={search}
            onChange={(e) => setSearch(e.target.value)}
            placeholder="Filter job_id, name, image…"
            aria-label="Filter sandboxes"
          />
          <div className="flex-between">
            <select
              className="select"
              value={stateFilter}
              onChange={(e) => setStateFilter(e.target.value as 'all' | SandboxRecord['state'])}
              aria-label="Filter sandbox state"
            >
              <option value="all">all states ({sandboxes.length})</option>
              <option value="running">running</option>
              <option value="stopped">stopped</option>
              <option value="pending">pending</option>
              <option value="exited">exited</option>
            </select>
            <span className="mono text-muted" style={{ fontSize: 11 }}>
              {filtered.length} shown
            </span>
          </div>
        </div>

        <div className="workbench-list-items">
          {filtered.length === 0 ? (
            <div className="empty-state">No sandboxes match filter.</div>
          ) : (
            filtered.map((sb) => {
              const isSelected = selected?.id === sb.id;
              return (
                <button
                  key={sb.id}
                  type="button"
                  className={`sb-row${isSelected ? ' selected' : ''}`}
                  onClick={() => onSelectSandbox(sb.id)}
                >
                  <div className="sb-row-top">
                    <span style={{ fontWeight: 600, fontSize: 12 }}>
                      {sb.name || sb.id}
                    </span>
                    <span className={stateBadgeClass(sb.state)}>
                      <span className={`status-dot ${sb.state === 'running' ? 'live' : sb.state === 'stopped' ? 'stopped' : ''}`} />
                      {sb.state}
                    </span>
                  </div>
                  <div className="mono text-muted" style={{ fontSize: 11 }}>{sb.id}</div>
                  <div className="sb-row-meta">
                    <span>{sb.vcpus}c · {Math.round(sb.ram_mib / 1024)}G</span>
                    <span>{sb.tier}</span>
                    <span>{sb.runtime}</span>
                    <span>{sb.placed_region ?? 'pending'}</span>
                  </div>
                </button>
              );
            })
          )}
        </div>
      </section>

      <section className="workbench-detail" aria-label="Sandbox detail workbench">
        {selected ? (
          <>
            <div className="workbench-detail-header">
              <div className="flex-between" style={{ flexWrap: 'wrap', gap: 10 }}>
                <div className="flex-col" style={{ gap: 3 }}>
                  <div className="flex-row">
                    <h2 className="card-title" style={{ fontSize: 15 }}>
                      {selected.name || selected.id}
                    </h2>
                    <span className={stateBadgeClass(selected.state)}>{selected.state}</span>
                    <span className="badge mono">{selected.runtime}</span>
                    <span className="badge mono">{selected.tier}</span>
                  </div>
                  <div className="flex-row mono text-secondary" style={{ fontSize: 11 }}>
                    <span>{selected.id}</span>
                    <span>·</span>
                    <span>{selected.image}</span>
                    <span>·</span>
                    <span>{selected.vcpus} vCPU / {selected.ram_mib} MiB</span>
                    <span>·</span>
                    <span>created {formatRelativeAge(selected.created_unix_ms)}</span>
                  </div>
                </div>

                <div className="row-actions">
                  {selected.state === 'running' && (
                    <button
                      type="button"
                      className="btn btn-sm"
                      disabled={actionBusy}
                      onClick={() => runAction(`Paused ${selected.id}`, () => api.pauseSandbox(selected.id))}
                    >
                      Pause
                    </button>
                  )}
                  {selected.state === 'stopped' && (
                    <button
                      type="button"
                      className="btn btn-primary btn-sm"
                      disabled={actionBusy}
                      onClick={() => runAction(`Resumed ${selected.id}`, () => api.resumeSandbox(selected.id, selected.last_snapshot_id))}
                    >
                      Resume
                    </button>
                  )}
                  {selected.state !== 'exited' && (
                    <button
                      type="button"
                      className="btn btn-danger btn-sm"
                      disabled={actionBusy}
                      onClick={() => runAction(`Terminated ${selected.id}`, () => api.terminateSandbox(selected.id))}
                    >
                      Terminate
                    </button>
                  )}
                </div>
              </div>

              {actionMsg && <div className="notice-bar">{actionMsg}</div>}

              <div className="tab-bar" role="tablist" aria-label="Workbench tabs">
                {TABS.map((tab) => (
                  <button
                    key={tab.id}
                    type="button"
                    role="tab"
                    aria-selected={activeTab === tab.id}
                    className={`tab-btn${activeTab === tab.id ? ' active' : ''}`}
                    onClick={() => onSelectTab(tab.id)}
                  >
                    {tab.label}
                  </button>
                ))}
              </div>
            </div>

            <div className="workbench-detail-body">
              {activeTab === 'terminal' && <TerminalTab api={api} jobId={selected.id} />}
              {activeTab === 'logs' && <LogsTab api={api} jobId={selected.id} />}
              {activeTab === 'metrics' && <MetricsTab api={api} jobId={selected.id} />}
              {activeTab === 'filesystem' && <FilesystemTab api={api} jobId={selected.id} />}
              {activeTab === 'desktop' && <DesktopTab api={api} jobId={selected.id} />}
              {activeTab === 'lineage' && (
                <LineageTab
                  api={api}
                  jobId={selected.id}
                  onRefreshSandboxes={onRefresh}
                  onSelectSandbox={onSelectSandbox}
                />
              )}
            </div>
          </>
        ) : (
          <div className="workbench-detail-body">
            <div className="empty-state">Select or create a sandbox to open the workbench.</div>
          </div>
        )}
      </section>
    </div>
  );
}
