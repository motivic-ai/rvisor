import type { ViewName } from '../types';

export interface TopBarProps {
  view: ViewName;
  pollIntervalMs: number;
  paused: boolean;
  onSelectView: (view: ViewName) => void;
  onChangePollInterval: (ms: number) => void;
  onTogglePause: () => void;
  onRefresh: () => void;
}

const VIEWS: readonly { id: ViewName; label: string }[] = [
  { id: 'sandboxes', label: 'Sandboxes' },
  { id: 'workers', label: 'Workers' },
  { id: 'quotas', label: 'Quotas' },
];

export function TopBar({
  view,
  pollIntervalMs,
  paused,
  onSelectView,
  onChangePollInterval,
  onTogglePause,
  onRefresh,
}: TopBarProps) {
  return (
    <header className="topbar">
      <div className="topbar-left">
        <span className="brand">rvisor</span>
        <span className="tag">read-only prototype</span>
        <nav className="nav" aria-label="Views">
          {VIEWS.map((v) => (
            <button
              key={v.id}
              type="button"
              className="nav-btn"
              data-view={v.id}
              aria-pressed={view === v.id ? 'true' : 'false'}
              onClick={() => onSelectView(v.id)}
            >
              {v.label}
            </button>
          ))}
        </nav>
      </div>
      <div className="topbar-right">
        <label className="ctrl-group" htmlFor="poll-interval">
          <span className="ctrl-label">Poll</span>
          <select
            id="poll-interval"
            className="ctrl-select"
            aria-label="Polling interval"
            value={String(pollIntervalMs)}
            onChange={(e) => {
              const val = Number(e.target.value);
              if (Number.isFinite(val) && val >= 250) {
                onChangePollInterval(val);
              }
            }}
          >
            <option value="1000">1s</option>
            <option value="2000">2s</option>
            <option value="5000">5s</option>
            <option value="10000">10s</option>
            <option value="30000">30s</option>
          </select>
        </label>
        <button
          type="button"
          id="poll-pause"
          className="ctrl-btn"
          aria-pressed={paused ? 'true' : 'false'}
          onClick={onTogglePause}
        >
          {paused ? 'Resume' : 'Pause'}
        </button>
        <button type="button" id="poll-now" className="ctrl-btn" onClick={onRefresh}>
          Refresh
        </button>
      </div>
    </header>
  );
}
