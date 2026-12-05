import type { ConsoleMode, NavView } from '../api/types';

const VIEW_TITLES: Record<NavView, string> = {
  sandboxes: 'Sandbox Workbench',
  apps: 'Apps & Warm Pools',
  data: 'Data Primitives Inspector',
  assets: 'Assets & Write-Only Secrets',
  fleet: 'Multi-Locale Fleet & Workers',
  billing: 'Billing & Usage',
};

interface TopBarProps {
  activeView: NavView;
  mode: ConsoleMode;
  apiHealthy: boolean;
  onToggleMode: () => void;
  onOpenCommandPalette: () => void;
  onOpenCreateSandbox: () => void;
  onRefresh: () => void;
}

export function TopBar({
  activeView,
  mode,
  apiHealthy,
  onToggleMode,
  onOpenCommandPalette,
  onOpenCreateSandbox,
  onRefresh,
}: TopBarProps) {
  return (
    <header className="topbar">
      <div className="topbar-left">
        <h1 className="topbar-title">{VIEW_TITLES[activeView]}</h1>
        <button
          type="button"
          className={`badge ${mode === 'live' ? (apiHealthy ? 'badge-running' : 'badge-error') : 'badge-stopped'}`}
          onClick={onToggleMode}
          title="Switch between Live API mode and Offline Preview mode"
        >
          <span className={`status-dot ${mode === 'live' ? (apiHealthy ? 'live' : 'error') : 'stopped'}`} />
          <span>{mode === 'live' ? (apiHealthy ? 'Live API' : 'Live (unreachable)') : 'Preview Mode'}</span>
        </button>
      </div>

      <div className="topbar-right">
        <button
          type="button"
          className="cmdk-trigger"
          onClick={onOpenCommandPalette}
          aria-label="Open command palette"
        >
          <span>Search or jump…</span>
          <span className="kbd">⌘K</span>
        </button>
        <button type="button" className="btn" onClick={onRefresh}>
          Refresh
        </button>
        <button type="button" className="btn btn-primary" onClick={onOpenCreateSandbox}>
          + New Sandbox
        </button>
      </div>
    </header>
  );
}
