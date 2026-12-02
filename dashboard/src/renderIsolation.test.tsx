import { act, useState, useSyncExternalStore } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { afterEach, beforeEach, describe, expect, it } from 'vitest';
import { SandboxGrid } from './components/SandboxGrid';
import { sandboxRowElementId } from './components/SandboxRow';
import { jobIdText, workerIdText } from './jobIdText';
import { dashInstrumentation, resetRowRenderCount } from './metrics';
import { SandboxStore } from './store';
import type { RawSandbox } from './types';

declare global {
  var IS_REACT_ACT_ENVIRONMENT: boolean | undefined;
}

function makeRows(count: number): RawSandbox[] {
  const rows: RawSandbox[] = [];
  for (let i = 1; i <= count; i++) {
    rows.push({
      job_id: jobIdText(0, i),
      state: 'running',
      runtime: 'rvisor',
      tenant_id: 1,
      worker_id: workerIdText((i % 8) + 1),
      attempt: 1,
      epoch: 1,
      control_endpoint: `127.0.0.1:${4101 + (i % 8)}`,
    });
  }
  return rows;
}

function GridHarness({
  store,
  selectedId,
}: {
  store: SandboxStore;
  selectedId: string | null;
}) {
  const snap = useSyncExternalStore(store.subscribe, store.getSnapshot);
  return (
    <SandboxGrid
      items={snap.visibleItems}
      flashingIds={snap.flashingIds}
      selectedId={selectedId}
      sort="id:asc"
      scrollToSelectedSeq={0}
      onSelect={() => {}}
      onToggleSort={() => {}}
    />
  );
}

describe('SandboxRow memoization and virtualization', () => {
  let container: HTMLDivElement;
  let root: Root;

  beforeEach(() => {
    globalThis.IS_REACT_ACT_ENVIRONMENT = true;
    resetRowRenderCount();
    Object.defineProperty(HTMLElement.prototype, 'clientHeight', {
      configurable: true,
      get: () => 600,
    });
    Object.defineProperty(HTMLElement.prototype, 'clientWidth', {
      configurable: true,
      get: () => 1200,
    });
    container = document.createElement('div');
    document.body.appendChild(container);
    root = createRoot(container);
  });

  afterEach(async () => {
    await act(async () => {
      root.unmount();
    });
    container.remove();
    delete (HTMLElement.prototype as { clientHeight?: number }).clientHeight;
    delete (HTMLElement.prototype as { clientWidth?: number }).clientWidth;
  });

  it('does not re-render unchanged rows when a poll mutates other rows', async () => {
    const store = new SandboxStore();
    const rows = makeRows(500);
    store.applySnapshot(rows, {
      total: rows.length,
      pending: 0,
      placed: 0,
      running: rows.length,
      exited: 0,
      shard_count: 1,
    });

    await act(async () => {
      root.render(<GridHarness store={store} selectedId={null} />);
    });

    // Virtualized window mounts far fewer rows than total (500).
    const mountedCount = dashInstrumentation.rows();
    expect(mountedCount).toBeGreaterThan(10);
    expect(mountedCount).toBeLessThan(60);
    expect(dashInstrumentation.renders).toBe(mountedCount);

    // ARIA grid reflects true total row count (header + 500 data rows).
    const grid = container.querySelector('[role="grid"]');
    expect(grid?.getAttribute('aria-rowcount')).toBe('501');

    // Poll 1: mutate ONLY offscreen rows (indices 200..209) -> 0 visible rows should re-render.
    const rendersBeforeOffscreen = dashInstrumentation.renders;
    const nextOffscreen = rows.map((r, idx) =>
      idx >= 200 && idx < 210 ? { ...r, state: 'exited', control_endpoint: '' } : r,
    );
    await act(async () => {
      store.applySnapshot(nextOffscreen, {
        total: nextOffscreen.length,
        pending: 0,
        placed: 0,
        running: nextOffscreen.length - 10,
        exited: 10,
        shard_count: 1,
      });
    });
    expect(dashInstrumentation.renders - rendersBeforeOffscreen).toBe(0);

    // Poll 2: mutate 2 visible rows (sequences 2 and 5) + 5 offscreen rows ->
    // EXACTLY 2 row renders (the 2 changed visible rows), 0 renders for all other mounted rows!
    const rendersBeforeVisible = dashInstrumentation.renders;
    const nextVisible = nextOffscreen.map((r, idx) => {
      if (idx === 1 || idx === 4 || (idx >= 300 && idx < 305)) {
        return { ...r, state: 'stopped', control_endpoint: '' };
      }
      return r;
    });
    await act(async () => {
      store.applySnapshot(nextVisible, {
        total: nextVisible.length,
        pending: 0,
        placed: 0,
        running: nextVisible.length - 17,
        exited: 17,
        shard_count: 1,
      });
    });
    expect(dashInstrumentation.renders - rendersBeforeVisible).toBe(2);

    // Changing selection re-renders only the newly selected row (1 render).
    const rendersBeforeSelect = dashInstrumentation.renders;
    await act(async () => {
      root.render(<GridHarness store={store} selectedId="job-0000000000000003" />);
    });
    expect(dashInstrumentation.renders - rendersBeforeSelect).toBe(1);

    // Moving selection to another row re-renders only the previous and next selected rows (2 renders).
    const rendersBeforeMove = dashInstrumentation.renders;
    await act(async () => {
      root.render(<GridHarness store={store} selectedId="job-0000000000000004" />);
    });
    expect(dashInstrumentation.renders - rendersBeforeMove).toBe(2);

    store.dispose();
  });

  it('sets aria-activedescendant to the active rendered row on arrow-key navigation', async () => {
    const store = new SandboxStore();
    const rows = makeRows(500);
    store.applySnapshot(rows, {
      total: rows.length,
      pending: 0,
      placed: 0,
      running: rows.length,
      exited: 0,
      shard_count: 1,
    });

    function InteractiveHarness() {
      const snap = useSyncExternalStore(store.subscribe, store.getSnapshot);
      const [selectedId, setSelectedId] = useState<string | null>(null);
      return (
        <SandboxGrid
          items={snap.visibleItems}
          flashingIds={snap.flashingIds}
          selectedId={selectedId}
          sort="id:asc"
          scrollToSelectedSeq={0}
          onSelect={setSelectedId}
          onToggleSort={() => {}}
        />
      );
    }

    await act(async () => {
      root.render(<InteractiveHarness />);
    });

    const viewport = container.querySelector<HTMLDivElement>('#vgrid-viewport')!;
    expect(viewport.getAttribute('aria-activedescendant')).toBeNull();

    await act(async () => {
      viewport.dispatchEvent(new KeyboardEvent('keydown', { key: 'ArrowDown', bubbles: true }));
    });
    expect(viewport.getAttribute('aria-activedescendant')).toBe(sandboxRowElementId('job-0000000000000001'));
    expect(document.getElementById(sandboxRowElementId('job-0000000000000001'))?.dataset.jobId).toBe('job-0000000000000001');

    await act(async () => {
      viewport.dispatchEvent(new KeyboardEvent('keydown', { key: 'ArrowDown', bubbles: true }));
    });
    expect(viewport.getAttribute('aria-activedescendant')).toBe(sandboxRowElementId('job-0000000000000002'));
    expect(document.getElementById(sandboxRowElementId('job-0000000000000002'))?.dataset.jobId).toBe('job-0000000000000002');

    await act(async () => {
      viewport.dispatchEvent(new KeyboardEvent('keydown', { key: 'End', bubbles: true }));
    });
    expect(viewport.getAttribute('aria-activedescendant')).toBe(sandboxRowElementId('job-00000000000000fm'));
    expect(document.getElementById(sandboxRowElementId('job-00000000000000fm'))?.dataset.jobId).toBe('job-00000000000000fm');

    store.dispose();
  });
});
