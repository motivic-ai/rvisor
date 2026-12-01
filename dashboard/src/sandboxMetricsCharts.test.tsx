import { act } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { SandboxMetricsCharts } from './components/SandboxMetricsCharts';
import { GIB_BYTES, MIB_BYTES, noSamplesMessage } from './sandboxMetrics';
import type { MetricsNoSamplesReason, SandboxMetricsResponse } from './types';

declare global {
  var IS_REACT_ACT_ENVIRONMENT: boolean | undefined;
}

function jsonResp(body: unknown, status = 200): Response {
  const text = typeof body === 'string' ? body : JSON.stringify(body);
  return {
    ok: status >= 200 && status < 300,
    status,
    text: async () => text,
  } as unknown as Response;
}

function makeMetricsPayload(
  overrides: Partial<SandboxMetricsResponse> = {},
): SandboxMetricsResponse {
  const base = 1_764_580_800_000;
  return {
    attempt: 1,
    interval_ms: 10_000,
    points: [
      { t_unix_ms: base, cpu_usec_total: 0, memory_bytes: 200 * MIB_BYTES, memory_peak_bytes: 250 * MIB_BYTES },
      { t_unix_ms: base + 10_000, cpu_usec_total: 5_000_000, memory_bytes: 260 * MIB_BYTES, memory_peak_bytes: 300 * MIB_BYTES },
      { t_unix_ms: base + 20_000, cpu_usec_total: 12_500_000, memory_bytes: 320 * MIB_BYTES, memory_peak_bytes: 380 * MIB_BYTES },
    ],
    requested: { cpu_millis: 1000, memory_mib: 512 },
    no_samples: null,
    ...overrides,
  };
}

function makeDeferred<T>() {
  let resolve!: (value: T) => void;
  let reject!: (reason?: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

describe('SandboxMetricsCharts rendering and polling', () => {
  let container: HTMLDivElement;
  let root: Root;
  let origFetch: typeof globalThis.fetch;
  let hiddenValue = false;

  beforeEach(() => {
    globalThis.IS_REACT_ACT_ENVIRONMENT = true;
    origFetch = globalThis.fetch;
    hiddenValue = false;
    Object.defineProperty(document, 'hidden', {
      configurable: true,
      get: () => hiddenValue,
    });
    container = document.createElement('div');
    document.body.appendChild(container);
    root = createRoot(container);
  });

  afterEach(async () => {
    vi.useRealTimers();
    await act(async () => {
      root.unmount();
    });
    container.remove();
    globalThis.fetch = origFetch;
    delete (document as { hidden?: boolean }).hidden;
  });

  it('shows a fixed-height placeholder while pending and then renders both SVG charts with summaries', async () => {
    const deferred = makeDeferred<Response>();
    globalThis.fetch = vi.fn(() => deferred.promise) as typeof fetch;

    await act(async () => {
      root.render(
        <SandboxMetricsCharts
          jobId="0:1"
          t0="2026-12-01T10:00:00Z"
          t1="2026-12-01T11:00:00Z"
          attempt={1}
        />,
      );
    });

    const placeholder = container.querySelector('.metrics-placeholder');
    expect(placeholder).not.toBeNull();
    expect(placeholder?.getAttribute('aria-busy')).toBe('true');
    expect(container.querySelectorAll('svg')).toHaveLength(0);

    await act(async () => {
      deferred.resolve(jsonResp(makeMetricsPayload()));
      await Promise.resolve();
    });

    expect(container.querySelector('.metrics-placeholder')).toBeNull();
    const svgs = container.querySelectorAll('svg');
    expect(svgs).toHaveLength(2);

    const cpuCard = container.querySelector('[data-chart="cpu"]')!;
    const memCard = container.querySelector('[data-chart="memory"]')!;
    expect(cpuCard.querySelector('[data-metric-last="cpu"]')?.textContent).toBe('0.75 cores');
    expect(memCard.querySelector('[data-metric-last="memory"]')?.textContent).toContain('320 MiB');
    expect(memCard.querySelector('[data-metric-last="memory"]')?.textContent).toContain('380 MiB');

    // Accessible summaries in <title> and aria-label.
    for (const svg of svgs) {
      const label = svg.getAttribute('aria-label') ?? '';
      const title = svg.querySelector('title')?.textContent ?? '';
      expect(label.length).toBeGreaterThan(20);
      expect(title).toBe(label);
    }

    // Requested lines and both memory series (current + lighter peak) exist.
    expect(cpuCard.querySelector('.metric-req-line')).not.toBeNull();
    expect(cpuCard.querySelector('.metric-req-label')?.textContent).toContain('req 1c');
    expect(memCard.querySelector('.metric-req-line')).not.toBeNull();
    expect(memCard.querySelector('.metric-req-label')?.textContent).toContain('req 512 MiB');
    expect(memCard.querySelectorAll('.metric-line-mem')).toHaveLength(1);
    expect(memCard.querySelectorAll('.metric-line-mem-peak')).toHaveLength(1);
  });

  it('draws gaps as separate polyline segments and chooses GiB for >= 2^30 bytes', async () => {
    const base = 1_764_580_800_000;
    const payload = makeMetricsPayload({
      requested: { cpu_millis: 2000, memory_mib: 2048 },
      points: [
        { t_unix_ms: base, cpu_usec_total: 0, memory_bytes: GIB_BYTES, memory_peak_bytes: 1.2 * GIB_BYTES },
        { t_unix_ms: base + 10_000, cpu_usec_total: 5_000_000, memory_bytes: 1.1 * GIB_BYTES, memory_peak_bytes: 1.2 * GIB_BYTES },
        { t_unix_ms: base + 20_000, cpu_usec_total: 10_000_000, memory_bytes: 1.15 * GIB_BYTES, memory_peak_bytes: 1.25 * GIB_BYTES },
        // Gap > 2 * 10_000
        { t_unix_ms: base + 60_000, cpu_usec_total: 25_000_000, memory_bytes: 1.3 * GIB_BYTES, memory_peak_bytes: 1.4 * GIB_BYTES },
        { t_unix_ms: base + 70_000, cpu_usec_total: 35_000_000, memory_bytes: 1.4 * GIB_BYTES, memory_peak_bytes: 1.5 * GIB_BYTES },
        { t_unix_ms: base + 80_000, cpu_usec_total: 45_000_000, memory_bytes: 1.5 * GIB_BYTES, memory_peak_bytes: 1.5 * GIB_BYTES },
      ],
    });
    globalThis.fetch = vi.fn(async () => jsonResp(payload)) as typeof fetch;

    await act(async () => {
      root.render(<SandboxMetricsCharts jobId="0:2" t0={null} t1={null} attempt={1} />);
    });
    await act(async () => {
      await Promise.resolve();
    });

    const cpuCard = container.querySelector('[data-chart="cpu"]')!;
    const memCard = container.querySelector('[data-chart="memory"]')!;
    expect(cpuCard.querySelectorAll('.metric-line-cpu')).toHaveLength(2);
    expect(memCard.querySelectorAll('.metric-line-mem')).toHaveLength(2);
    expect(memCard.querySelectorAll('.metric-line-mem-peak')).toHaveLength(2);
    expect(memCard.querySelector('.metric-title')?.textContent).toBe('Memory (GiB)');
    expect(memCard.querySelector('[data-metric-last="memory"]')?.textContent).toContain('1.50 GiB');
  });

  it('renders a single-point response with a memory point and a plain CPU notice (no empty axis)', async () => {
    const payload = makeMetricsPayload({
      points: [
        {
          t_unix_ms: 1_764_580_800_000,
          cpu_usec_total: 100_000,
          memory_bytes: 256 * MIB_BYTES,
          memory_peak_bytes: 300 * MIB_BYTES,
        },
      ],
    });
    globalThis.fetch = vi.fn(async () => jsonResp(payload)) as typeof fetch;

    await act(async () => {
      root.render(<SandboxMetricsCharts jobId="0:9" t0={null} t1={null} attempt={1} />);
    });
    await act(async () => {
      await Promise.resolve();
    });

    const cpuCard = container.querySelector('[data-chart="cpu"]')!;
    const memCard = container.querySelector('[data-chart="memory"]')!;
    expect(cpuCard.querySelector('svg')).toBeNull();
    expect(cpuCard.querySelector('.metric-empty-note')?.textContent).toContain('two consecutive');
    expect(memCard.querySelector('svg')).not.toBeNull();
    expect(memCard.querySelectorAll('.metric-dot-mem')).toHaveLength(1);
    expect(memCard.querySelectorAll('.metric-dot-mem-peak')).toHaveLength(1);
  });

  it('renders a plain sentence for each no_samples reason with no empty axes', async () => {
    const reasons: MetricsNoSamplesReason[] = [
      'never_sampled',
      'expired',
      'runtime_has_no_cgroup',
      'worker_gone',
    ];

    for (const reason of reasons) {
      globalThis.fetch = vi.fn(async () =>
        jsonResp(makeMetricsPayload({ no_samples: reason, points: [] })),
      ) as typeof fetch;

      await act(async () => {
        root.render(
          <SandboxMetricsCharts
            jobId={`0:${reasons.indexOf(reason) + 1}`}
            t0="2026-12-01T10:00:00Z"
            t1="2026-12-01T11:00:00Z"
            attempt={1}
          />,
        );
      });
      await act(async () => {
        await Promise.resolve();
      });

      expect(container.querySelectorAll('svg')).toHaveLength(0);
      const msg = container.querySelector('.metrics-message')?.textContent ?? '';
      expect(msg).toBe(noSamplesMessage(reason));
    }
  });

  it('renders a plain sentence for 404, 501, network failure, and invalid response with no empty axes', async () => {
    const cases: { name: string; responder: () => Promise<Response>; expectedSubstr: string }[] = [
      {
        name: '404',
        responder: async () => jsonResp({ error: 'not_found' }, 404),
        expectedSubstr: 'not found',
      },
      {
        name: '501',
        responder: async () => jsonResp({ error: 'not_implemented' }, 501),
        expectedSubstr: 'not supported',
      },
      {
        name: 'network',
        responder: async () => {
          throw new TypeError('network down');
        },
        expectedSubstr: 'Failed to load metrics',
      },
      {
        name: 'invalid',
        responder: async () => jsonResp({ bad: true }, 200),
        expectedSubstr: 'invalid response',
      },
    ];

    for (let i = 0; i < cases.length; i++) {
      globalThis.fetch = vi.fn(cases[i].responder) as typeof fetch;
      await act(async () => {
        root.render(<SandboxMetricsCharts jobId={`1:${i + 1}`} t0={null} t1={null} attempt={1} />);
      });
      await act(async () => {
        await Promise.resolve();
      });
      expect(container.querySelectorAll('svg')).toHaveLength(0);
      expect(container.querySelector('.metrics-message')?.textContent).toContain(
        cases[i].expectedSubstr,
      );
    }
  });

  it('polls on open, respects max(5s, interval_ms), pauses while hidden, and cancels on close or selection change', async () => {
    vi.useFakeTimers();
    const calls: { url: string; signal: AbortSignal }[] = [];
    let currentIntervalMs = 2000; // smaller than 5s minimum -> must clamp to 5000ms

    globalThis.fetch = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
      const url = typeof input === 'string' ? input : input.toString();
      calls.push({ url, signal: init!.signal! });
      return jsonResp(makeMetricsPayload({ interval_ms: currentIntervalMs }));
    }) as typeof fetch;

    // Closed pane: 0 fetches.
    await act(async () => {
      root.render(<SandboxMetricsCharts jobId={null} t0={null} t1={null} attempt={null} />);
    });
    expect(calls).toHaveLength(0);

    // Open pane: 1 immediate fetch with encoded id + t0 + t1 + attempt.
    await act(async () => {
      root.render(
        <SandboxMetricsCharts
          jobId="0:7"
          t0="2026-12-01T10:00:00Z"
          t1="2026-12-01T11:00:00Z"
          attempt={2}
        />,
      );
    });
    expect(calls).toHaveLength(1);
    expect(calls[0].url).toContain('/v1/frontend/sandboxes/0%3A7/metrics?');
    expect(calls[0].url).toContain('attempt=2');

    // Before 5s (even though interval_ms was 2000): still 1 call.
    await act(async () => {
      await vi.advanceTimersByTimeAsync(4999);
    });
    expect(calls).toHaveLength(1);

    // At 5s: 2nd call fires; switch response interval_ms to 10_000.
    currentIntervalMs = 10_000;
    await act(async () => {
      await vi.advanceTimersByTimeAsync(1);
    });
    expect(calls).toHaveLength(2);

    // Hide document before the 10s poll fires: must NOT poll while hidden.
    hiddenValue = true;
    await act(async () => {
      document.dispatchEvent(new Event('visibilitychange'));
      await vi.advanceTimersByTimeAsync(30_000);
    });
    expect(calls).toHaveLength(2);

    // Become visible again after overdue interval: fetches immediately.
    hiddenValue = false;
    await act(async () => {
      document.dispatchEvent(new Event('visibilitychange'));
    });
    expect(calls).toHaveLength(3);

    // Change selection while a fetch is in flight -> previous signal aborted, new id fetched.
    const pending = makeDeferred<Response>();
    globalThis.fetch = vi.fn((input: RequestInfo | URL, init?: RequestInit) => {
      const url = typeof input === 'string' ? input : input.toString();
      calls.push({ url, signal: init!.signal! });
      return pending.promise;
    }) as typeof fetch;

    await act(async () => {
      root.render(
        <SandboxMetricsCharts
          jobId="0:8"
          t0="2026-12-01T10:00:00Z"
          t1="2026-12-01T11:00:00Z"
          attempt={1}
        />,
      );
    });
    expect(calls).toHaveLength(4);
    expect(calls[3].signal.aborted).toBe(false);

    // Close pane: aborts in-flight fetch and stops future timers.
    await act(async () => {
      root.render(<SandboxMetricsCharts jobId={null} t0={null} t1={null} attempt={null} />);
    });
    expect(calls[3].signal.aborted).toBe(true);

    await act(async () => {
      await vi.advanceTimersByTimeAsync(30_000);
    });
    expect(calls).toHaveLength(4);
  });
});
