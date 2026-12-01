import { act, useState, useSyncExternalStore } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { App, type AppProps } from './App';
import { SandboxGrid, type SandboxGridProps } from './components/SandboxGrid';
import { sandboxRowElementId } from './components/SandboxRow';
import { dashInstrumentation, resetRowRenderCount } from './metrics';
import { MIB_BYTES } from './sandboxMetrics';
import { SandboxStore } from './store';
import type { RawSandbox } from './types';

let gridRenderCount = 0;

vi.mock('./components/SandboxGrid', async (importOriginal) => {
  const actual = await importOriginal<typeof import('./components/SandboxGrid')>();
  return {
    ...actual,
    SandboxGrid(props: SandboxGridProps) {
      gridRenderCount += 1;
      return actual.SandboxGrid(props);
    },
  };
});

declare global {
  var IS_REACT_ACT_ENVIRONMENT: boolean | undefined;
}

function makeRows(count: number): RawSandbox[] {
  const rows: RawSandbox[] = [];
  for (let i = 1; i <= count; i++) {
    rows.push({
      job_id: `0:${i}`,
      state: 'running',
      runtime: 'rvisor',
      tenant_id: 1,
      worker_id: (i % 8) + 1,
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
    gridRenderCount = 0;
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

    // Poll 2: mutate 2 visible rows (0:2 and 0:5) + 5 offscreen rows ->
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
      root.render(<GridHarness store={store} selectedId="0:3" />);
    });
    expect(dashInstrumentation.renders - rendersBeforeSelect).toBe(1);

    // Moving selection to another row re-renders only the previous and next selected rows (2 renders).
    const rendersBeforeMove = dashInstrumentation.renders;
    await act(async () => {
      root.render(<GridHarness store={store} selectedId="0:4" />);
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
    expect(viewport.getAttribute('aria-activedescendant')).toBe(sandboxRowElementId('0:1'));
    expect(document.getElementById(sandboxRowElementId('0:1'))?.dataset.jobId).toBe('0:1');

    await act(async () => {
      viewport.dispatchEvent(new KeyboardEvent('keydown', { key: 'ArrowDown', bubbles: true }));
    });
    expect(viewport.getAttribute('aria-activedescendant')).toBe(sandboxRowElementId('0:2'));
    expect(document.getElementById(sandboxRowElementId('0:2'))?.dataset.jobId).toBe('0:2');

    await act(async () => {
      viewport.dispatchEvent(new KeyboardEvent('keydown', { key: 'End', bubbles: true }));
    });
    expect(viewport.getAttribute('aria-activedescendant')).toBe(sandboxRowElementId('0:500'));
    expect(document.getElementById(sandboxRowElementId('0:500'))?.dataset.jobId).toBe('0:500');

    store.dispose();
  });

  it('does not re-render App, SandboxGrid, or SandboxRow when detail-pane metrics arrive and refresh', async () => {
    vi.useFakeTimers();
    const origFetch = globalThis.fetch;
    window.history.replaceState(null, '', '/?id=0:1');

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

    let metricsPollCount = 0;
    const base = 1_764_580_800_000;
    globalThis.fetch = vi.fn(async (input: RequestInfo | URL) => {
      const url = typeof input === 'string' ? input : input.toString();
      if (url.includes('/metrics')) {
        metricsPollCount += 1;
        const step = metricsPollCount * 10_000;
        const body = JSON.stringify({
          attempt: 1,
          interval_ms: 5000,
          points: [
            { t_unix_ms: base, cpu_usec_total: 0, memory_bytes: 128 * MIB_BYTES, memory_peak_bytes: 160 * MIB_BYTES },
            {
              t_unix_ms: base + step,
              cpu_usec_total: step * 500,
              memory_bytes: (128 + metricsPollCount * 16) * MIB_BYTES,
              memory_peak_bytes: (160 + metricsPollCount * 16) * MIB_BYTES,
            },
          ],
          requested: { cpu_millis: 1000, memory_mib: 512 },
          no_samples: null,
        });
        return { ok: true, status: 200, text: async () => body } as unknown as Response;
      }
      const detailBody = JSON.stringify({ job_id: '0:1', state: 'running', attempt: 1 });
      return { ok: true, status: 200, text: async () => detailBody } as unknown as Response;
    }) as typeof fetch;

    let appRenderCount = 0;
    function CountedApp(props: AppProps) {
      appRenderCount += 1;
      return App(props);
    }

    try {
      await act(async () => {
        root.render(<CountedApp store={store} autoPoll={false} />);
      });
      await act(async () => {
        await Promise.resolve();
      });

      expect(metricsPollCount).toBe(1);
      expect(container.querySelectorAll('#detail-pane svg')).toHaveLength(2);
      expect(container.querySelector('[data-metric-last="memory"]')?.textContent).toContain('144 MiB');
      expect(appRenderCount).toBeGreaterThan(0);
      expect(gridRenderCount).toBeGreaterThan(0);

      // Subsequent metrics poll updates the charts without re-rendering App, SandboxGrid, or SandboxRow.
      const appRendersBefore = appRenderCount;
      const gridRendersBefore = gridRenderCount;
      const rowRendersBefore = dashInstrumentation.renders;
      await act(async () => {
        await vi.advanceTimersByTimeAsync(5000);
        await Promise.resolve();
      });

      expect(metricsPollCount).toBe(2);
      expect(container.querySelector('[data-metric-last="memory"]')?.textContent).toContain('160 MiB');
      expect(appRenderCount - appRendersBefore).toBe(0);
      expect(gridRenderCount - gridRendersBefore).toBe(0);
      expect(dashInstrumentation.renders - rowRendersBefore).toBe(0);
    } finally {
      vi.useRealTimers();
      globalThis.fetch = origFetch;
      window.history.replaceState(null, '', '/');
      store.dispose();
    }
  });
});
