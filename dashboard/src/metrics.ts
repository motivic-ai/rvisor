// Always-on, low-overhead instrumentation hooks exposed at `window.__dash`.

const MAX_POLLS = 1000;
const MAX_EVENTS = 5000;
const MAX_LONGTASKS = 5000;

export interface VisibleRange {
  start: number;
  end: number;
}

export interface PollRecord {
  sent: number;
  received: number;
  applied: number;
  painted: number | null;
  bytes: number;
  status: number;
}

export interface PerfEntryRecord {
  name: string;
  duration: number;
  startTime: number;
}

export interface DashInstrumentation {
  rows: () => number;
  total: () => number;
  visibleRange: () => VisibleRange;
  firstPainted: Map<string, number>;
  polls: PollRecord[];
  events: PerfEntryRecord[];
  longTasks: PerfEntryRecord[];
  readonly renders: number;
}

declare global {
  interface Window {
    __dash: DashInstrumentation;
  }
}

export function epochNow(): number {
  return performance.timeOrigin + performance.now();
}

let getRows: () => number = () => 0;
let getTotal: () => number = () => 0;
let getVisibleRange: () => VisibleRange = () => ({ start: 0, end: 0 });
let rowRenderCount = 0;

const firstPainted = new Map<string, number>();
const polls: PollRecord[] = [];
const events: PerfEntryRecord[] = [];
const longTasks: PerfEntryRecord[] = [];

const pendingFirstPaintIds = new Set<string>();
let pendingPollRecords: PollRecord[] = [];
let paintRafScheduled = false;

function flushPaintFrame(): void {
  paintRafScheduled = false;
  const ts = epochNow();

  const pollBatch = pendingPollRecords;
  pendingPollRecords = [];
  for (let i = 0; i < pollBatch.length; i++) {
    pollBatch[i].painted = ts;
  }

  for (const id of pendingFirstPaintIds) {
    if (!firstPainted.has(id)) {
      firstPainted.set(id, ts);
    }
  }
  pendingFirstPaintIds.clear();
}

export function prunePaintedIds(removedIds: readonly string[]): void {
  for (let i = 0; i < removedIds.length; i++) {
    const id = removedIds[i];
    firstPainted.delete(id);
    pendingFirstPaintIds.delete(id);
  }
}

export function schedulePaintStamp(
  newIds: readonly string[] | null,
  pollRec: PollRecord | null,
): void {
  if (pollRec) {
    pendingPollRecords.push(pollRec);
  }
  if (newIds && newIds.length > 0) {
    for (let i = 0; i < newIds.length; i++) {
      const id = newIds[i];
      if (!firstPainted.has(id)) {
        pendingFirstPaintIds.add(id);
      }
    }
  }
  if (!paintRafScheduled && (pendingPollRecords.length > 0 || pendingFirstPaintIds.size > 0)) {
    paintRafScheduled = true;
    if (typeof requestAnimationFrame === 'function') {
      requestAnimationFrame(flushPaintFrame);
    } else {
      setTimeout(flushPaintFrame, 0);
    }
  }
}

export function recordPoll(entry: {
  sent: number;
  received: number;
  applied: number;
  painted?: number | null;
  bytes: number;
  status: number;
}): PollRecord {
  const rec: PollRecord = {
    sent: entry.sent,
    received: entry.received,
    applied: entry.applied,
    painted: entry.painted ?? null,
    bytes: entry.bytes,
    status: entry.status,
  };
  polls.push(rec);
  if (polls.length > MAX_POLLS) {
    polls.splice(0, polls.length - MAX_POLLS);
  }
  return rec;
}

export function bindViewAccessors(accessors: {
  rows?: () => number;
  total?: () => number;
  visibleRange?: () => VisibleRange;
}): void {
  if (accessors.rows) getRows = accessors.rows;
  if (accessors.total) getTotal = accessors.total;
  if (accessors.visibleRange) getVisibleRange = accessors.visibleRange;
}

export function incrementRowRenders(): void {
  rowRenderCount += 1;
}

export function resetRowRenderCount(): void {
  rowRenderCount = 0;
}

export function resetFirstPainted(): void {
  firstPainted.clear();
  pendingFirstPaintIds.clear();
}

function initObservers(): void {
  if (typeof PerformanceObserver === 'undefined') {
    return;
  }
  const supported = Array.isArray(PerformanceObserver.supportedEntryTypes)
    ? PerformanceObserver.supportedEntryTypes
    : [];

  if (supported.includes('event')) {
    try {
      const eventObs = new PerformanceObserver((list) => {
        const entries = list.getEntries();
        for (let i = 0; i < entries.length; i++) {
          const e = entries[i];
          events.push({
            name: e.name,
            duration: e.duration,
            startTime: performance.timeOrigin + e.startTime,
          });
        }
        if (events.length > MAX_EVENTS) {
          events.splice(0, events.length - MAX_EVENTS);
        }
      });
      eventObs.observe({
        type: 'event',
        durationThreshold: 16,
        buffered: true,
      } as PerformanceObserverInit);
    } catch {
      // Ignore if event timing options are unsupported in this runtime.
    }
  }

  if (supported.includes('longtask')) {
    try {
      const ltObs = new PerformanceObserver((list) => {
        const entries = list.getEntries();
        for (let i = 0; i < entries.length; i++) {
          const e = entries[i];
          longTasks.push({
            name: e.name,
            duration: e.duration,
            startTime: performance.timeOrigin + e.startTime,
          });
        }
        if (longTasks.length > MAX_LONGTASKS) {
          longTasks.splice(0, longTasks.length - MAX_LONGTASKS);
        }
      });
      ltObs.observe({ type: 'longtask', buffered: true });
    } catch {
      // Ignore if longtask observer is unsupported.
    }
  }
}

initObservers();

export const dashInstrumentation: DashInstrumentation = {
  rows: () => getRows(),
  total: () => getTotal(),
  visibleRange: () => getVisibleRange(),
  firstPainted,
  polls,
  events,
  longTasks,
  get renders() {
    return rowRenderCount;
  },
};

if (typeof window !== 'undefined') {
  window.__dash = dashInstrumentation;
}
