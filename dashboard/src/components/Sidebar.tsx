import type { ConsoleMode, NavView } from '../api/types';

export interface SidebarCounts {
  sandboxes: number;
  apps: number;
  assets: number;
  workers: number;
}

interface SidebarProps {
  activeView: NavView;
  onSelectView: (view: NavView) => void;
  counts: SidebarCounts;
  mode: ConsoleMode;
  apiHealthy: boolean;
}

const NAV_ITEMS: Array<{ id: NavView; label: string; countKey?: keyof SidebarCounts }> = [
  { id: 'sandboxes', label: 'Sandboxes', countKey: 'sandboxes' },
  { id: 'apps', label: 'Apps & Pools', countKey: 'apps' },
  { id: 'data', label: 'Data Inspector' },
  { id: 'assets', label: 'Assets & Secrets', countKey: 'assets' },
  { id: 'fleet', label: 'Fleet & Workers', countKey: 'workers' },
  { id: 'billing', label: 'Billing & Usage' },
];

export function Sidebar({ activeView, onSelectView, counts, mode, apiHealthy }: SidebarProps) {
  return (
    <aside className="sidebar" aria-label="Primary navigation">
      <div className="sidebar-brand">
        <span className="brand-mark" aria-hidden="true">r</span>
        <span className="brand-title">rvisor</span>
        <span className="brand-tag">opal</span>
      </div>

      <nav className="nav-section">
        <div className="nav-section-label">Console</div>
        {NAV_ITEMS.map((item) => {
          const isActive = activeView === item.id;
          const count = item.countKey ? counts[item.countKey] : undefined;
          return (
            <button
              key={item.id}
              type="button"
              className={`nav-item${isActive ? ' active' : ''}`}
              aria-current={isActive ? 'page' : undefined}
              onClick={() => onSelectView(item.id)}
            >
              <span>{item.label}</span>
              {count !== undefined && <span className="nav-item-count">{count}</span>}
            </button>
          );
        })}
      </nav>

      <div className="sidebar-footer">
        <div className="flex-between">
          <span>API Endpoint</span>
          <span className="mono">{mode === 'live' ? '/v1' : 'preview'}</span>
        </div>
        <div className="flex-between">
          <span>Status</span>
          <span className="flex-row" style={{ gap: 5 }}>
            <span className={`status-dot ${mode === 'live' ? (apiHealthy ? 'live' : 'error') : 'stopped'}`} />
            <span className="mono">{mode === 'live' ? (apiHealthy ? 'connected' : 'offline') : 'demo'}</span>
          </span>
        </div>
      </div>
    </aside>
  );
}
