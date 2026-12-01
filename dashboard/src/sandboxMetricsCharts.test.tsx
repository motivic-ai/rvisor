import { act, StrictMode } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { DetailPane } from './components/DetailPane';
import { ReadyMetricsCharts, SandboxMetricsCharts } from './components/SandboxMetricsCharts';
import {
  GIB_BYTES,
  MAX_DATE_UNIX_MS,
  MIB_BYTES,
  noSamplesMessage,
} from './sandboxMetrics';
import './style.css';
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
        { t_unix_ms: base, cpu_usec_total: 0, memory_bytes: GIB_BYTES, memory_peak_bytes: Math.round(1.2 * GIB_BYTES) },
        { t_unix_ms: base + 10_000, cpu_usec_total: 5_000_000, memory_bytes: Math.round(1.1 * GIB_BYTES), memory_peak_bytes: Math.round(1.2 * GIB_BYTES) },
        { t_unix_ms: base + 20_000, cpu_usec_total: 10_000_000, memory_bytes: Math.round(1.15 * GIB_BYTES), memory_peak_bytes: Math.round(1.25 * GIB_BYTES) },
        // Gap > 2 * 10_000
        { t_unix_ms: base + 60_000, cpu_usec_total: 25_000_000, memory_bytes: Math.round(1.3 * GIB_BYTES), memory_peak_bytes: Math.round(1.4 * GIB_BYTES) },
        { t_unix_ms: base + 70_000, cpu_usec_total: 35_000_000, memory_bytes: Math.round(1.4 * GIB_BYTES), memory_peak_bytes: Math.round(1.5 * GIB_BYTES) },
        { t_unix_ms: base + 80_000, cpu_usec_total: 45_000_000, memory_bytes: Math.round(1.5 * GIB_BYTES), memory_peak_bytes: Math.round(1.5 * GIB_BYTES) },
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
        root.render(
          <SandboxMetricsCharts
            key={cases[i].name}
            jobId={`1:${i + 1}`}
            t0={null}
            t1={null}
            attempt={1}
          />,
        );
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
      const attempt = Number(new URL(url, 'http://localhost').searchParams.get('attempt') ?? '1');
      return jsonResp(makeMetricsPayload({ attempt, interval_ms: currentIntervalMs }));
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

  it('fetches under <StrictMode> and keeps exactly one visibilitychange listener while open and zero after close', async () => {
    const activeListeners = new Set<EventListenerOrEventListenerObject>();
    const origAdd = Document.prototype.addEventListener;
    const origRemove = Document.prototype.removeEventListener;
    const addSpy = vi.spyOn(document, 'addEventListener').mockImplementation(
      function (
        this: Document,
        type: string,
        listener: EventListenerOrEventListenerObject,
        options?: boolean | AddEventListenerOptions,
      ) {
        if (type === 'visibilitychange') {
          activeListeners.add(listener);
        }
        return origAdd.call(this, type, listener, options);
      },
    );
    const removeSpy = vi.spyOn(document, 'removeEventListener').mockImplementation(
      function (
        this: Document,
        type: string,
        listener: EventListenerOrEventListenerObject,
        options?: boolean | EventListenerOptions,
      ) {
        if (type === 'visibilitychange') {
          activeListeners.delete(listener);
        }
        return origRemove.call(this, type, listener, options);
      },
    );

    const fetchMock = vi.fn(async () => jsonResp(makeMetricsPayload()));
    globalThis.fetch = fetchMock as typeof fetch;

    try {
      await act(async () => {
        root.render(
          <StrictMode>
            <SandboxMetricsCharts
              jobId="0:1"
              t0="2026-12-01T10:00:00Z"
              t1="2026-12-01T11:00:00Z"
              attempt={1}
            />
          </StrictMode>,
        );
      });
      await act(async () => {
        await Promise.resolve();
      });

      expect(fetchMock).toHaveBeenCalled();
      expect(container.querySelectorAll('svg')).toHaveLength(2);
      expect(activeListeners.size).toBe(1);

      await act(async () => {
        root.render(
          <StrictMode>
            <SandboxMetricsCharts jobId={null} t0={null} t1={null} attempt={null} />
          </StrictMode>,
        );
      });

      expect(activeListeners.size).toBe(0);
    } finally {
      addSpy.mockRestore();
      removeSpy.mockRestore();
    }
  });

  it('ignores a late answer for the previous sandbox even if fetch ignores AbortSignal', async () => {
    const first = makeDeferred<Response>();
    const second = makeDeferred<Response>();
    const signals: AbortSignal[] = [];

    globalThis.fetch = vi.fn((input: RequestInfo | URL, init?: RequestInit) => {
      const url = typeof input === 'string' ? input : input.toString();
      if (init?.signal) signals.push(init.signal);
      if (url.includes('0%3A1')) return first.promise;
      return second.promise;
    }) as typeof fetch;

    await act(async () => {
      root.render(<SandboxMetricsCharts jobId="0:1" t0={null} t1={null} attempt={1} />);
    });

    await act(async () => {
      root.render(<SandboxMetricsCharts jobId="0:2" t0={null} t1={null} attempt={1} />);
    });
    expect(signals[0].aborted).toBe(true);

    const base = 1_764_580_800_000;
    const payload2 = makeMetricsPayload({
      points: [
        { t_unix_ms: base, cpu_usec_total: 0, memory_bytes: 100 * MIB_BYTES, memory_peak_bytes: 100 * MIB_BYTES },
        { t_unix_ms: base + 10_000, cpu_usec_total: 2_000_000, memory_bytes: 111 * MIB_BYTES, memory_peak_bytes: 120 * MIB_BYTES },
      ],
    });
    await act(async () => {
      second.resolve(jsonResp(payload2));
      await Promise.resolve();
    });
    expect(container.querySelector('[data-metric-last="cpu"]')?.textContent).toBe('0.20 cores');
    expect(container.querySelector('[data-metric-last="memory"]')?.textContent).toContain('111 MiB');

    // Late resolution for 0:1 must NOT overwrite 0:2's chart.
    const payload1 = makeMetricsPayload({
      points: [
        { t_unix_ms: base, cpu_usec_total: 0, memory_bytes: 400 * MIB_BYTES, memory_peak_bytes: 400 * MIB_BYTES },
        { t_unix_ms: base + 10_000, cpu_usec_total: 9_000_000, memory_bytes: 450 * MIB_BYTES, memory_peak_bytes: 450 * MIB_BYTES },
      ],
    });
    await act(async () => {
      first.resolve(jsonResp(payload1));
      await Promise.resolve();
    });
    expect(container.querySelector('[data-metric-last="cpu"]')?.textContent).toBe('0.20 cores');
    expect(container.querySelector('[data-metric-last="memory"]')?.textContent).toContain('111 MiB');
  });

  it('aborts and ignores a late answer for the previous attempt (including null -> N mid-flight)', async () => {
    const first = makeDeferred<Response>();
    const second = makeDeferred<Response>();
    const calls: { url: string; signal: AbortSignal }[] = [];

    globalThis.fetch = vi.fn((input: RequestInfo | URL, init?: RequestInit) => {
      const url = typeof input === 'string' ? input : input.toString();
      calls.push({ url, signal: init!.signal! });
      return calls.length === 1 ? first.promise : second.promise;
    }) as typeof fetch;

    await act(async () => {
      root.render(<SandboxMetricsCharts jobId="0:1" t0={null} t1={null} attempt={null} />);
    });
    expect(calls).toHaveLength(1);
    expect(calls[0].url).not.toContain('attempt=');

    // Attempt resolves to 2 while initial request is still in flight -> must abort and refetch attempt=2.
    await act(async () => {
      root.render(<SandboxMetricsCharts jobId="0:1" t0={null} t1={null} attempt={2} />);
    });
    expect(calls).toHaveLength(2);
    expect(calls[0].signal.aborted).toBe(true);
    expect(calls[1].url).toContain('attempt=2');

    // Late attempt-1 response from the first request must NOT render under attempt 2.
    await act(async () => {
      first.resolve(jsonResp(makeMetricsPayload({ attempt: 1 })));
      await Promise.resolve();
    });
    expect(container.querySelectorAll('svg')).toHaveLength(0);
    expect(container.querySelector('.metrics-placeholder')).not.toBeNull();

    // Resolving attempt-2 response renders the chart.
    const base = 1_764_580_800_000;
    await act(async () => {
      second.resolve(
        jsonResp(
          makeMetricsPayload({
            attempt: 2,
            points: [
              { t_unix_ms: base, cpu_usec_total: 0, memory_bytes: 128 * MIB_BYTES, memory_peak_bytes: 128 * MIB_BYTES },
              { t_unix_ms: base + 10_000, cpu_usec_total: 4_000_000, memory_bytes: 150 * MIB_BYTES, memory_peak_bytes: 160 * MIB_BYTES },
            ],
          }),
        ),
      );
      await Promise.resolve();
    });
    expect(container.querySelectorAll('svg')).toHaveLength(2);
    expect(container.querySelector('[data-metric-last="cpu"]')?.textContent).toBe('0.40 cores');
  });

  it('shows an error state instead of a chart when the server returns a different attempt than asked', async () => {
    globalThis.fetch = vi.fn(async () =>
      jsonResp(makeMetricsPayload({ attempt: 1 })),
    ) as typeof fetch;

    await act(async () => {
      root.render(<SandboxMetricsCharts jobId="0:1" t0={null} t1={null} attempt={2} />);
    });
    await act(async () => {
      await Promise.resolve();
    });

    expect(container.querySelectorAll('svg')).toHaveLength(0);
    expect(container.querySelector('.metrics-message')?.textContent).toContain('different attempt');
  });

  it('ignores detail.attempt in DetailPane when detail.job_id does not match selectedId', async () => {
    const urls: string[] = [];
    globalThis.fetch = vi.fn(async (input: RequestInfo | URL) => {
      const url = typeof input === 'string' ? input : input.toString();
      urls.push(url);
      const attempt = url.includes('attempt=5') ? 5 : 2;
      return jsonResp(makeMetricsPayload({ attempt }));
    }) as typeof fetch;

    // Stale detail belongs to 0:1 (attempt 9), selected sandbox is 0:2 (sandboxAttempt 2).
    await act(async () => {
      root.render(
        <DetailPane
          selectedId="0:2"
          active
          sandboxAttempt={2}
          t0={null}
          t1={null}
          detail={{ job_id: '0:1', state: 'running', attempt: 9 }}
          detailMessage={null}
          onClose={() => {}}
          onUpdateTimeRange={() => {}}
        />,
      );
    });
    await act(async () => {
      await Promise.resolve();
    });
    expect(urls).toHaveLength(1);
    expect(urls[0]).toContain('0%3A2');
    expect(urls[0]).toContain('attempt=2');
    expect(urls[0]).not.toContain('attempt=9');

    // Matching detail for 0:2 with attempt 5 is used.
    await act(async () => {
      root.render(
        <DetailPane
          selectedId="0:2"
          active
          sandboxAttempt={2}
          t0={null}
          t1={null}
          detail={{ job_id: '0:2', state: 'running', attempt: 5 }}
          detailMessage={null}
          onClose={() => {}}
          onUpdateTimeRange={() => {}}
        />,
      );
    });
    await act(async () => {
      await Promise.resolve();
    });
    expect(urls[urls.length - 1]).toContain('attempt=5');
  });

  it('shows a one-sentence error state instead of drawing wrong rates when a counter exceeds 2^53', async () => {
    const base = 1_764_580_800_000;
    const payload = makeMetricsPayload({
      points: [
        { t_unix_ms: base, cpu_usec_total: 0, memory_bytes: 128 * MIB_BYTES, memory_peak_bytes: 128 * MIB_BYTES },
        {
          t_unix_ms: base + 10_000,
          cpu_usec_total: 2 ** 53 + 1024,
          memory_bytes: 140 * MIB_BYTES,
          memory_peak_bytes: 160 * MIB_BYTES,
        },
      ],
    });
    globalThis.fetch = vi.fn(async () => jsonResp(payload)) as typeof fetch;

    await act(async () => {
      root.render(<SandboxMetricsCharts jobId="0:3" t0={null} t1={null} attempt={1} />);
    });
    await act(async () => {
      await Promise.resolve();
    });

    expect(container.querySelectorAll('svg')).toHaveLength(0);
    expect(container.querySelector('.metrics-message')?.textContent).toBe(
      'Failed to load metrics: the server returned an invalid response.',
    );
  });

  it('never emits NaN or Infinity into any SVG attribute even with hostile type-valid inputs', async () => {
    const hostilePayloads: SandboxMetricsResponse[] = [
      {
        attempt: 1,
        interval_ms: 0,
        points: [
          { t_unix_ms: MAX_DATE_UNIX_MS, cpu_usec_total: 0, memory_bytes: 5e-324, memory_peak_bytes: 5e-324 },
          { t_unix_ms: MAX_DATE_UNIX_MS + 1000, cpu_usec_total: 1.6e308, memory_bytes: 1.6e308, memory_peak_bytes: 1.6e308 },
        ],
        requested: { cpu_millis: 1.6e308, memory_mib: 1.6e308 },
        no_samples: null,
      },
      {
        attempt: 1,
        interval_ms: Number.NaN,
        points: [
          { t_unix_ms: Number.MAX_VALUE, cpu_usec_total: 5e-324, memory_bytes: 5e-324, memory_peak_bytes: 5e-324 },
        ],
        requested: { cpu_millis: Number.POSITIVE_INFINITY, memory_mib: Number.POSITIVE_INFINITY },
        no_samples: null,
      },
      {
        attempt: 1,
        interval_ms: Number.POSITIVE_INFINITY,
        points: [
          { t_unix_ms: 1_764_580_800_000, cpu_usec_total: 0, memory_bytes: 0, memory_peak_bytes: 0 },
          { t_unix_ms: 1_764_580_800_001, cpu_usec_total: 5e-324, memory_bytes: 5e-324, memory_peak_bytes: 5e-324 },
          { t_unix_ms: Number.NaN, cpu_usec_total: Number.NaN, memory_bytes: Number.NaN, memory_peak_bytes: Number.NaN },
        ],
        requested: { cpu_millis: Number.NaN, memory_mib: Number.NaN },
        no_samples: null,
      },
    ];

    for (const payload of hostilePayloads) {
      await act(async () => {
        root.render(<ReadyMetricsCharts data={payload} />);
      });

      const svgs = container.querySelectorAll('svg');
      expect(svgs.length).toBeGreaterThan(0);
      for (const svg of svgs) {
        const nodes = [svg, ...Array.from(svg.querySelectorAll('*'))];
        for (const el of nodes) {
          for (const attr of Array.from(el.attributes)) {
            expect(attr.value).not.toMatch(/NaN|Infinity/);
          }
        }
        expect(svg.textContent ?? '').not.toMatch(/NaN|Infinity/);
      }
    }
  });

  it('stops asking for the rest of the page life after 501 across reselects, timers, and visibility toggles', async () => {
    vi.useFakeTimers();
    const fetchMock = vi.fn(async () => jsonResp({ error: 'not_implemented' }, 501));
    globalThis.fetch = fetchMock as typeof fetch;

    await act(async () => {
      root.render(<SandboxMetricsCharts jobId="0:1" t0={null} t1={null} attempt={1} />);
    });
    await act(async () => {
      await Promise.resolve();
    });
    expect(fetchMock).toHaveBeenCalledTimes(1);
    expect(container.querySelector('.metrics-message')?.textContent).toContain('not supported');

    // Timers and visibility toggles must not trigger another fetch.
    await act(async () => {
      await vi.advanceTimersByTimeAsync(60_000);
    });
    hiddenValue = true;
    await act(async () => {
      document.dispatchEvent(new Event('visibilitychange'));
    });
    hiddenValue = false;
    await act(async () => {
      document.dispatchEvent(new Event('visibilitychange'));
      await vi.advanceTimersByTimeAsync(60_000);
    });
    expect(fetchMock).toHaveBeenCalledTimes(1);

    // Close pane and select a different sandbox: shows the one-sentence notice immediately with zero fetches.
    await act(async () => {
      root.render(<SandboxMetricsCharts jobId={null} t0={null} t1={null} attempt={null} />);
    });
    await act(async () => {
      root.render(<SandboxMetricsCharts jobId="0:2" t0={null} t1={null} attempt={1} />);
    });
    expect(fetchMock).toHaveBeenCalledTimes(1);
    expect(container.querySelector('.metrics-placeholder')).toBeNull();
    expect(container.querySelectorAll('svg')).toHaveLength(0);
    expect(container.querySelector('.metrics-message')?.textContent).toContain('not supported');

    // Further timers and visibility toggles on the new sandbox still never fetch.
    hiddenValue = true;
    await act(async () => {
      document.dispatchEvent(new Event('visibilitychange'));
    });
    hiddenValue = false;
    await act(async () => {
      document.dispatchEvent(new Event('visibilitychange'));
      await vi.advanceTimersByTimeAsync(60_000);
    });
    expect(fetchMock).toHaveBeenCalledTimes(1);
  });

  it('enforces the >= 5s retry floor after HTTP 500 and network errors even when prior interval_ms was smaller', async () => {
    vi.useFakeTimers();
    const base = 1_764_580_800_000;
    const fastPayload = makeMetricsPayload({
      interval_ms: 1000,
      points: [
        { t_unix_ms: base, cpu_usec_total: 0, memory_bytes: 200 * MIB_BYTES, memory_peak_bytes: 220 * MIB_BYTES },
        { t_unix_ms: base + 1000, cpu_usec_total: 500_000, memory_bytes: 210 * MIB_BYTES, memory_peak_bytes: 230 * MIB_BYTES },
      ],
    });
    let callCount = 0;
    globalThis.fetch = vi.fn(async () => {
      callCount += 1;
      if (callCount === 1) {
        return jsonResp(fastPayload);
      }
      if (callCount === 2) {
        return jsonResp({ error: 'internal' }, 500);
      }
      if (callCount === 3) {
        throw new TypeError('network down');
      }
      return jsonResp(fastPayload);
    }) as typeof fetch;

    await act(async () => {
      root.render(<SandboxMetricsCharts jobId="0:5" t0={null} t1={null} attempt={1} />);
    });
    await act(async () => {
      await Promise.resolve();
    });
    expect(callCount).toBe(1);

    // 2nd call fires at 5s and returns HTTP 500.
    await act(async () => {
      await vi.advanceTimersByTimeAsync(5000);
      await Promise.resolve();
    });
    expect(callCount).toBe(2);
    expect(container.querySelector('.metrics-message')?.textContent).toContain('HTTP 500');

    // Must not retry before 5s after 500.
    await act(async () => {
      await vi.advanceTimersByTimeAsync(4999);
    });
    expect(callCount).toBe(2);

    // Retries at 5s -> throws network error.
    await act(async () => {
      await vi.advanceTimersByTimeAsync(1);
      await Promise.resolve();
    });
    expect(callCount).toBe(3);
    expect(container.querySelector('.metrics-message')?.textContent).toContain('Failed to load metrics');

    // Must not retry before 5s after network failure.
    await act(async () => {
      await vi.advanceTimersByTimeAsync(4999);
    });
    expect(callCount).toBe(3);

    // Retries at 5s and recovers.
    await act(async () => {
      await vi.advanceTimersByTimeAsync(1);
      await Promise.resolve();
    });
    expect(callCount).toBe(4);
    expect(container.querySelectorAll('svg')).toHaveLength(2);
  });

  it('wraps .metric-card-head on narrow panes', async () => {
    await act(async () => {
      root.render(<ReadyMetricsCharts data={makeMetricsPayload()} />);
    });

    const heads = container.querySelectorAll('.metric-card-head');
    expect(heads).toHaveLength(2);
    for (const head of heads) {
      expect(window.getComputedStyle(head).flexWrap).toBe('wrap');
    }
  });
});
