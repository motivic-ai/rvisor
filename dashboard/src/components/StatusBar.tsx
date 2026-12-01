import { useSyncExternalStore } from 'react';
import { fmtUtcClock } from '../format';

export interface StatusSnapshot {
  readonly text: string;
  readonly meta: string;
  readonly isError: boolean;
}

export class StatusStore {
  private snapshot: StatusSnapshot = {
    text: 'Initializing…',
    meta: '',
    isError: false,
  };
  private listeners = new Set<() => void>();

  subscribe = (listener: () => void): (() => void) => {
    this.listeners.add(listener);
    return () => {
      this.listeners.delete(listener);
    };
  };

  getSnapshot = (): StatusSnapshot => this.snapshot;

  private emit(): void {
    for (const listener of this.listeners) {
      listener();
    }
  }

  setOk(text: string, meta = ''): void {
    if (
      !this.snapshot.isError &&
      this.snapshot.text === text &&
      this.snapshot.meta === meta
    ) {
      return;
    }
    this.snapshot = { text, meta, isError: false };
    this.emit();
  }

  setPaused(lastGoodReadMs: number): void {
    this.snapshot = {
      text: `Paused · last read ${fmtUtcClock(lastGoodReadMs)}`,
      meta: this.snapshot.meta,
      isError: false,
    };
    this.emit();
  }

  setError(httpStatus: number, lastGoodReadMs: number, detail?: string): void {
    const base = httpStatus > 0 ? `HTTP ${httpStatus}` : 'Network error';
    const codeText = detail ? `${base} (${detail})` : base;
    const lastText = fmtUtcClock(lastGoodReadMs);
    this.snapshot = {
      text: `${codeText} — last good read ${lastText} (showing cached data)`,
      meta: this.snapshot.meta,
      isError: true,
    };
    this.emit();
  }
}

export function StatusBar({ store }: { store: StatusStore }) {
  const status = useSyncExternalStore(store.subscribe, store.getSnapshot);
  return (
    <footer
      id="status-bar"
      className={`status-bar${status.isError ? ' is-error' : ''}`}
      role="status"
      aria-live="polite"
    >
      <span id="status-text" className="status-text">
        {status.text}
      </span>
      <span id="status-meta" className="status-meta num">
        {status.meta}
      </span>
    </footer>
  );
}
