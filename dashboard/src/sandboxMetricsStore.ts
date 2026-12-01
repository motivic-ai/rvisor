import {
  metricsErrorMessage,
  noSamplesMessage,
  parseSandboxMetricsResponse,
} from './sandboxMetrics';
import type { SandboxMetricsResponse } from './types';

export const MIN_METRICS_POLL_MS = 5000;
const DEFAULT_METRICS_POLL_MS = 10_000;
const DEFAULT_WINDOW_MS = 60 * 60_000;

export type SandboxMetricsStatus = 'idle' | 'loading' | 'ready' | 'empty' | 'error';

export interface SandboxMetricsSnapshot {
  readonly status: SandboxMetricsStatus;
  readonly data: SandboxMetricsResponse | null;
  readonly message: string | null;
}

export interface MetricsPollTarget {
  readonly jobId: string;
  readonly t0: string | null;
  readonly t1: string | null;
  readonly attempt: number | null;
}

const IDLE_SNAPSHOT: SandboxMetricsSnapshot = {
  status: 'idle',
  data: null,
  message: null,
};

function isAbortError(err: unknown): boolean {
  return typeof err === 'object' && err !== null && (err as { name?: string }).name === 'AbortError';
}

function isDocumentHidden(): boolean {
  return typeof document !== 'undefined' && document.hidden;
}

export function buildMetricsUrl(target: MetricsPollTarget, nowMs: number = Date.now()): string {
  const parsedT0 = target.t0 ? Date.parse(target.t0) : Number.NaN;
  const parsedT1 = target.t1 ? Date.parse(target.t1) : Number.NaN;
  const t1Ms = Number.isFinite(parsedT1) ? parsedT1 : nowMs;
  const t0Ms = Number.isFinite(parsedT0) ? parsedT0 : t1Ms - DEFAULT_WINDOW_MS;

  const params = new URLSearchParams();
  params.set('t0', String(Math.trunc(t0Ms)));
  params.set('t1', String(Math.trunc(t1Ms)));
  if (target.attempt !== null && Number.isSafeInteger(target.attempt) && target.attempt >= 0) {
    params.set('attempt', String(target.attempt));
  }
  return `/v1/frontend/sandboxes/${encodeURIComponent(target.jobId)}/metrics?${params.toString()}`;
}

/**
 * External store managing per-sandbox metrics polling via `useSyncExternalStore`.
 * Owned inside `DetailPane` so metrics updates never re-render `App` or `SandboxGrid`.
 */
export class SandboxMetricsStore {
  private snapshot: SandboxMetricsSnapshot = IDLE_SNAPSHOT;
  private listeners = new Set<() => void>();

  private target: MetricsPollTarget | null = null;
  private gen = 0;
  private timer: ReturnType<typeof setTimeout> | null = null;
  private abortController: AbortController | null = null;
  private lastIntervalMs = DEFAULT_METRICS_POLL_MS;
  private lastResponseAttempt: number | null = null;
  private nextPollAt = 0;
  private serverNotSupported = false;
  private inFlight = false;
  private listeningVisibility = false;

  subscribe = (listener: () => void): (() => void) => {
    this.listeners.add(listener);
    return () => {
      this.listeners.delete(listener);
    };
  };

  getSnapshot = (): SandboxMetricsSnapshot => this.snapshot;

  private emit(next: SandboxMetricsSnapshot): void {
    this.snapshot = next;
    for (const listener of this.listeners) {
      listener();
    }
  }

  private clearTimer(): void {
    if (this.timer !== null) {
      clearTimeout(this.timer);
      this.timer = null;
    }
  }

  private cancelInFlight(): void {
    this.gen += 1;
    this.clearTimer();
    if (this.abortController !== null) {
      this.abortController.abort();
      this.abortController = null;
    }
    this.inFlight = false;
  }

  private onVisibilityChange = (): void => {
    if (this.serverNotSupported || this.target === null) return;
    if (isDocumentHidden()) {
      this.clearTimer();
      return;
    }
    if (this.inFlight || this.timer !== null) return;
    const remaining = Math.max(0, this.nextPollAt - Date.now());
    if (remaining === 0) {
      void this.fetchOnce();
    } else {
      this.scheduleAfter(remaining);
    }
  };

  private setVisibilityListening(active: boolean): void {
    if (typeof document === 'undefined') return;
    if (active && !this.listeningVisibility) {
      document.addEventListener('visibilitychange', this.onVisibilityChange);
      this.listeningVisibility = true;
    } else if (!active && this.listeningVisibility) {
      document.removeEventListener('visibilitychange', this.onVisibilityChange);
      this.listeningVisibility = false;
    }
  }

  private scheduleAfter(delayMs: number): void {
    this.clearTimer();
    if (this.serverNotSupported || this.target === null) return;
    const clamped = Math.max(0, delayMs);
    this.nextPollAt = Date.now() + clamped;
    if (isDocumentHidden()) return;
    const myGen = this.gen;
    this.timer = setTimeout(() => {
      this.timer = null;
      if (this.serverNotSupported || myGen !== this.gen || this.target === null) {
        return;
      }
      if (isDocumentHidden()) return;
      void this.fetchOnce();
    }, clamped);
  }

  private async fetchOnce(): Promise<void> {
    const target = this.target;
    if (this.serverNotSupported || target === null || isDocumentHidden()) return;

    this.clearTimer();
    if (this.abortController !== null) {
      this.abortController.abort();
    }
    const myGen = ++this.gen;
    const controller = new AbortController();
    this.abortController = controller;
    this.inFlight = true;

    const isCurrent = () =>
      !this.serverNotSupported &&
      myGen === this.gen &&
      !controller.signal.aborted &&
      this.target !== null &&
      this.target.jobId === target.jobId &&
      this.target.t0 === target.t0 &&
      this.target.t1 === target.t1 &&
      this.target.attempt === target.attempt;

    let nextDelay = Math.max(MIN_METRICS_POLL_MS, this.lastIntervalMs);

    try {
      const url = buildMetricsUrl(target);
      const resp = await fetch(url, {
        headers: { Accept: 'application/json' },
        cache: 'no-store',
        signal: controller.signal,
      });
      if (!isCurrent()) return;

      if (!resp.ok) {
        this.lastResponseAttempt = null;
        if (resp.status === 501) {
          this.serverNotSupported = true;
          this.clearTimer();
          this.setVisibilityListening(false);
        }
        this.emit({
          status: 'error',
          data: null,
          message: metricsErrorMessage(resp.status),
        });
        return;
      }

      const text = await resp.text();
      if (!isCurrent()) return;

      let raw: unknown;
      try {
        raw = JSON.parse(text);
      } catch {
        this.lastResponseAttempt = null;
        this.emit({
          status: 'error',
          data: null,
          message: metricsErrorMessage(resp.status, 'invalid'),
        });
        return;
      }

      const parsed = parseSandboxMetricsResponse(raw);
      if (!parsed) {
        this.lastResponseAttempt = null;
        this.emit({
          status: 'error',
          data: null,
          message: metricsErrorMessage(resp.status, 'invalid'),
        });
        return;
      }

      if (target.attempt !== null && parsed.attempt !== target.attempt) {
        this.lastResponseAttempt = null;
        this.emit({
          status: 'error',
          data: null,
          message: metricsErrorMessage(resp.status, 'attempt_mismatch'),
        });
        return;
      }

      this.lastIntervalMs = parsed.interval_ms;
      this.lastResponseAttempt = parsed.attempt;
      nextDelay = Math.max(MIN_METRICS_POLL_MS, parsed.interval_ms);

      if (parsed.no_samples !== null) {
        this.emit({
          status: 'empty',
          data: parsed,
          message: noSamplesMessage(parsed.no_samples),
        });
      } else {
        this.emit({
          status: 'ready',
          data: parsed,
          message: null,
        });
      }
    } catch (err) {
      if (!isCurrent() || isAbortError(err)) return;
      this.lastResponseAttempt = null;
      this.emit({
        status: 'error',
        data: null,
        message: metricsErrorMessage(0, 'network'),
      });
    } finally {
      if (this.abortController === controller) {
        this.abortController = null;
        this.inFlight = false;
      }
      if (isCurrent()) {
        this.scheduleAfter(nextDelay);
      }
    }
  }

  syncTarget(next: MetricsPollTarget | null): void {
    if (next === null) {
      const wasActive = this.target !== null || this.snapshot.status !== 'idle';
      this.target = null;
      this.lastResponseAttempt = null;
      this.cancelInFlight();
      this.setVisibilityListening(false);
      if (wasActive) {
        this.emit(IDLE_SNAPSHOT);
      }
      return;
    }

    if (this.serverNotSupported) {
      this.target = next;
      this.lastResponseAttempt = null;
      this.cancelInFlight();
      this.setVisibilityListening(false);
      const msg = metricsErrorMessage(501);
      if (this.snapshot.status !== 'error' || this.snapshot.message !== msg) {
        this.emit({
          status: 'error',
          data: null,
          message: msg,
        });
      }
      return;
    }

    const prev = this.target;
    if (prev !== null && prev.jobId === next.jobId && prev.t0 === next.t0 && prev.t1 === next.t1) {
      if (prev.attempt === next.attempt) {
        return;
      }
      // Avoid duplicate initial fetch only if an attempt-less fetch already settled with this attempt.
      if (
        prev.attempt === null &&
        next.attempt !== null &&
        !this.inFlight &&
        this.lastResponseAttempt === next.attempt
      ) {
        this.target = next;
        return;
      }
    }

    this.target = next;
    this.lastIntervalMs = DEFAULT_METRICS_POLL_MS;
    this.lastResponseAttempt = null;
    this.nextPollAt = 0;
    this.cancelInFlight();
    this.setVisibilityListening(true);
    this.emit({ status: 'loading', data: null, message: null });

    if (!isDocumentHidden()) {
      void this.fetchOnce();
    }
  }

  stop(): void {
    this.target = null;
    this.lastResponseAttempt = null;
    this.cancelInFlight();
    this.setVisibilityListening(false);
  }
}
