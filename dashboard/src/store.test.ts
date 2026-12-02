import { afterEach, describe, expect, it, vi } from 'vitest';
import { jobIdText, workerIdText } from './jobIdText';
import { dashInstrumentation, resetFirstPainted, schedulePaintStamp } from './metrics';
import { FLASH_DURATION_MS, SandboxStore } from './store';
import type { RawSandbox, SandboxSummary } from './types';
import { ALL_STATES } from './urlState';

const STATES = ['pending', 'placed', 'running', 'stopped', 'exited'] as const;

function makeSyntheticRows(count: number, shards = 4): RawSandbox[] {
  const rows: RawSandbox[] = [];
  for (let i = 0; i < count; i++) {
    const shard = i % shards;
    const seq = Math.floor(i / shards) + 1;
    const state = STATES[(i * 7 + shard) % STATES.length];
    const workerNumber = (i % 16) + 1;
    const workerId = state === 'pending' ? null : workerIdText(workerNumber);
    rows.push({
      job_id: jobIdText(shard, seq),
      state,
      runtime: i % 20 === 0 ? 'bare' : 'rvisor',
      tenant_id: (i % 4) + 1,
      worker_id: workerId,
      attempt: state === 'pending' ? null : 1,
      epoch: state === 'pending' ? null : 1,
      control_endpoint: state === 'running' ? `127.0.0.1:${4100 + workerNumber}` : '',
      exit:
        state === 'exited' || state === 'stopped'
          ? {
              reason: state === 'stopped' ? 'moved' : 'exited',
              exit_code: 0,
              exited_at_unix_ms: 0,
              exit_count: 1,
            }
          : null,
    });
  }
  return rows;
}

function makeSummary(rows: readonly RawSandbox[], shards = 4): SandboxSummary {
  let pending = 0;
  let placed = 0;
  let running = 0;
  let exited = 0;
  for (const r of rows) {
    if (r.state === 'pending') pending++;
    else if (r.state === 'placed') placed++;
    else if (r.state === 'running') running++;
    else exited++;
  }
  return { total: rows.length, pending, placed, running, exited, shard_count: shards };
}

async function waitForFilterDone(store: SandboxStore): Promise<void> {
  for (let i = 0; i < 200 && store.getSnapshot().isFiltering; i++) {
    await new Promise((r) => setTimeout(r, 5));
  }
  expect(store.getSnapshot().isFiltering).toBe(false);
}

describe('SandboxStore', () => {
  afterEach(() => {
    vi.useRealTimers();
  });

  it('applies keyed diffs: adds, removes, updates changed, preserves unchanged identity, notifies once per poll', () => {
    vi.useFakeTimers();
    const store = new SandboxStore();
    const notifications = vi.fn();
    store.subscribe(notifications);

    const initial: RawSandbox[] = [
      { job_id: 'job-0000000000000001', state: 'running', runtime: 'rvisor', tenant_id: 1, worker_id: workerIdText(1), attempt: 1, epoch: 1, control_endpoint: '127.0.0.1:4101' },
      { job_id: 'job-0000000000000002', state: 'pending', runtime: 'rvisor', tenant_id: 2 },
      { job_id: 'job-0000000000000003', state: 'placed', runtime: 'bare', tenant_id: 1, worker_id: workerIdText(2), attempt: 1, epoch: 1 },
    ];

    const diff1 = store.applySnapshot(initial, makeSummary(initial));
    expect(diff1).toEqual({ addedIds: ['job-0000000000000001', 'job-0000000000000002', 'job-0000000000000003'], changedCount: 0, removedCount: 0 });
    expect(notifications).toHaveBeenCalledTimes(1);

    const ref01 = store.get('job-0000000000000001');
    const ref02 = store.get('job-0000000000000002');
    const ref03 = store.get('job-0000000000000003');
    expect(ref01).not.toBeNull();
    expect(ref02).not.toBeNull();
    expect(ref03).not.toBeNull();

    // Poll 2:
    // - job-0000000000000001 unchanged -> must keep exact object reference
    // - job-0000000000000002 transitions pending -> placed -> new object + flashing
    // - job-0000000000000003 removed
    // - job-0000000000000004 added
    const next: RawSandbox[] = [
      { job_id: 'job-0000000000000001', state: 'running', runtime: 'rvisor', tenant_id: 1, worker_id: workerIdText(1), attempt: 1, epoch: 1, control_endpoint: '127.0.0.1:4101' },
      { job_id: 'job-0000000000000002', state: 'placed', runtime: 'rvisor', tenant_id: 2, worker_id: workerIdText(3), attempt: 1, epoch: 1 },
      { job_id: 'job-0000000000000004', state: 'running', runtime: 'rvisor', tenant_id: 3, worker_id: workerIdText(4), attempt: 1, epoch: 1, control_endpoint: '127.0.0.1:4104' },
    ];

    const diff2 = store.applySnapshot(next, makeSummary(next));
    expect(diff2).toEqual({ addedIds: ['job-0000000000000004'], changedCount: 1, removedCount: 1 });
    expect(notifications).toHaveBeenCalledTimes(2);
    expect(store.size()).toBe(3);

    // Unchanged row preserves exact identity.
    expect(store.get('job-0000000000000001')).toBe(ref01);
    // Changed row gets a new record with updated state.
    const next02 = store.get('job-0000000000000002');
    expect(next02).not.toBe(ref02);
    expect(next02?.state).toBe('placed');
    // Removed row is gone; added row exists.
    expect(store.get('job-0000000000000003')).toBeNull();
    expect(store.get('job-0000000000000004')?.state).toBe('running');

    // Only state-changed row flashes.
    const snapAfterPoll2 = store.getSnapshot();
    expect(snapAfterPoll2.flashingIds.has('job-0000000000000002')).toBe(true);
    expect(snapAfterPoll2.flashingIds.has('job-0000000000000001')).toBe(false);
    expect(snapAfterPoll2.flashingIds.has('job-0000000000000004')).toBe(false);

    // Shared timer clears the flash without changing `visibleItems` array reference.
    const itemsRef = snapAfterPoll2.visibleItems;
    vi.advanceTimersByTime(FLASH_DURATION_MS + 10);
    expect(store.getSnapshot().flashingIds.size).toBe(0);
    expect(store.getSnapshot().visibleItems).toBe(itemsRef);

    store.dispose();
  });

  it('filters and sorts 4,000 synthetic rows accurately across all sort modes and filters', async () => {
    const store = new SandboxStore();
    // Shuffle input order to ensure sort does not rely on incoming order.
    const rows = makeSyntheticRows(4000, 4).reverse();
    store.applySnapshot(rows, makeSummary(rows, 4));

    // 1. Default id:asc — (shard, sequence) order (sequence 2 before 10, shard 0 before shard 1).
    let items = store.getSnapshot().visibleItems;
    expect(items.length).toBe(4000);
    expect(items[0].job_id).toBe('job-0000000000000001');
    expect(items[1].job_id).toBe('job-0000000000000002');
    expect(items[9].job_id).toBe('job-000000000000000a');
    expect(items[1000].job_id).toBe('job-000g000000000001');
    for (let i = 1; i < items.length; i++) {
      const prev = items[i - 1];
      const cur = items[i];
      expect(prev.job_id < cur.job_id).toBe(true);
    }

    // 2. id:desc
    store.setFilter({ q: '', states: new Set(ALL_STATES), sort: 'id:desc' });
    await waitForFilterDone(store);
    items = store.getSnapshot().visibleItems;
    expect(items.length).toBe(4000);
    expect(items[0].job_id).toBe('job-001g0000000000z8');
    expect(items[items.length - 1].job_id).toBe('job-0000000000000001');
    for (let i = 1; i < items.length; i++) {
      const prev = items[i - 1];
      const cur = items[i];
      expect(prev.job_id > cur.job_id).toBe(true);
    }

    // 3. state:asc (exited < pending < placed < running < stopped, tie-broken by id:asc)
    store.setFilter({ q: '', states: new Set(ALL_STATES), sort: 'state:asc' });
    await waitForFilterDone(store);
    items = store.getSnapshot().visibleItems;
    expect(items.length).toBe(4000);
    for (let i = 1; i < items.length; i++) {
      const prev = items[i - 1];
      const cur = items[i];
      const cmp =
        prev._stateRank - cur._stateRank || (prev.job_id < cur.job_id ? -1 : 1);
      expect(cmp).toBeLessThan(0);
    }

    // 4. state:desc (stopped > running > placed > pending > exited, tie-broken by id:asc)
    store.setFilter({ q: '', states: new Set(ALL_STATES), sort: 'state:desc' });
    await waitForFilterDone(store);
    items = store.getSnapshot().visibleItems;
    expect(items.length).toBe(4000);
    for (let i = 1; i < items.length; i++) {
      const prev = items[i - 1];
      const cur = items[i];
      const cmp =
        cur._stateRank - prev._stateRank || (prev.job_id < cur.job_id ? -1 : 1);
      expect(cmp).toBeLessThan(0);
    }

    // 5. State toggle subset + substring query on id
    store.setFilter({ q: '00001a', states: new Set(['running', 'pending']), sort: 'id:asc' });
    await waitForFilterDone(store);
    items = store.getSnapshot().visibleItems;
    const expected = rows.filter(
      (r) =>
        (r.state === 'running' || r.state === 'pending') &&
        (r.job_id.toLowerCase().includes('00001a') || (r.state ?? '').toLowerCase().includes('00001a')),
    );
    expect(items.length).toBe(expected.length);
    for (const item of items) {
      expect(['running', 'pending']).toContain(item.state);
      expect(item.job_id).toContain('00001a');
    }

    // 6. Query matching state name (case-insensitive)
    store.setFilter({ q: 'STOPPED', states: new Set(ALL_STATES), sort: 'id:asc' });
    await waitForFilterDone(store);
    items = store.getSnapshot().visibleItems;
    expect(items.length).toBe(rows.filter((r) => r.state === 'stopped').length);
    expect(items.every((r) => r.state === 'stopped')).toBe(true);

    // 7. All state toggles disabled -> 0 items
    store.setFilter({ q: '', states: new Set(), sort: 'id:asc' });
    await waitForFilterDone(store);
    expect(store.getSnapshot().visibleItems.length).toBe(0);

    store.dispose();
  });

  it('bounds window.__dash.firstPainted and pending ids to the live row count under churn', () => {
    resetFirstPainted();
    const rafQueue: FrameRequestCallback[] = [];
    const origRaf = globalThis.requestAnimationFrame;
    globalThis.requestAnimationFrame = ((cb: FrameRequestCallback) => {
      rafQueue.push(cb);
      return rafQueue.length;
    }) as typeof requestAnimationFrame;

    const flushRaf = () => {
      while (rafQueue.length > 0) {
        const cb = rafQueue.shift()!;
        cb(performance.now());
      }
    };

    try {
      const store = new SandboxStore();

      // Replace the row set 6 times with full churn, flushing rAF every round.
      for (let round = 0; round < 6; round++) {
        const base = round * 100;
        const rows: RawSandbox[] = [];
        for (let i = 0; i < 100; i++) {
          rows.push({
            job_id: jobIdText(0, base + i + 1),
            state: 'running',
            runtime: 'rvisor',
            tenant_id: 1,
          });
        }
        const { addedIds } = store.applySnapshot(rows, makeSummary(rows, 1));
        schedulePaintStamp(addedIds, null);
        flushRaf();
        expect(dashInstrumentation.firstPainted.size).toBeLessThanOrEqual(store.size());
        expect(dashInstrumentation.firstPainted.size).toBe(100);
      }

      // Churn 4 more times WITHOUT flushing rAF (simulating a throttled background tab),
      // then shrink to 25 rows and flush once: removed pending ids must not leak into firstPainted.
      for (let round = 6; round < 10; round++) {
        const base = round * 100;
        const count = round === 9 ? 25 : 100;
        const rows: RawSandbox[] = [];
        for (let i = 0; i < count; i++) {
          rows.push({
            job_id: jobIdText(0, base + i + 1),
            state: 'running',
            runtime: 'rvisor',
            tenant_id: 1,
          });
        }
        const { addedIds } = store.applySnapshot(rows, makeSummary(rows, 1));
        schedulePaintStamp(addedIds, null);
        expect(dashInstrumentation.firstPainted.size).toBeLessThanOrEqual(store.size());
      }

      flushRaf();
      expect(store.size()).toBe(25);
      expect(dashInstrumentation.firstPainted.size).toBe(25);
      for (const id of dashInstrumentation.firstPainted.keys()) {
        expect(store.get(id)).not.toBeNull();
      }

      store.dispose();
    } finally {
      globalThis.requestAnimationFrame = origRaf;
      resetFirstPainted();
    }
  });
});
