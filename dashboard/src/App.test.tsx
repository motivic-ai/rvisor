import { act } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { App } from './App';
import { resetFirstPainted } from './metrics';

declare global {
  var IS_REACT_ACT_ENVIRONMENT: boolean | undefined;
}

function jsonResponse(body: string, status = 200): Response {
  const bytes = new TextEncoder().encode(body);
  return {
    ok: status >= 200 && status < 300,
    status,
    arrayBuffer: async () => bytes.buffer.slice(bytes.byteOffset, bytes.byteOffset + bytes.byteLength),
    text: async () => body,
  } as unknown as Response;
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

describe('App polling and detail fetch hardening', () => {
  let container: HTMLDivElement;
  let root: Root;
  let origFetch: typeof globalThis.fetch;

  beforeEach(() => {
    globalThis.IS_REACT_ACT_ENVIRONMENT = true;
    resetFirstPainted();
    window.history.replaceState(null, '', '/');
    origFetch = globalThis.fetch;
    container = document.createElement('div');
    document.body.appendChild(container);
    root = createRoot(container);
  });

  afterEach(async () => {
    await act(async () => {
      root.unmount();
    });
    container.remove();
    globalThis.fetch = origFetch;
    window.history.replaceState(null, '', '/');
  });

  it('calls statusStore.setError on malformed 200 JSON bodies with no unhandled rejection', async () => {
    const unhandled: unknown[] = [];
    const onUnhandled = (ev: PromiseRejectionEvent) => {
      unhandled.push(ev.reason);
    };
    window.addEventListener('unhandledrejection', onUnhandled);

    globalThis.fetch = vi.fn(async () => jsonResponse('{not valid json', 200)) as typeof fetch;

    try {
      await act(async () => {
        root.render(<App autoPoll />);
      });
      await act(async () => {
        await Promise.resolve();
      });

      const statusBar = container.querySelector('#status-bar');
      const statusText = container.querySelector('#status-text')?.textContent ?? '';
      expect(statusBar?.classList.contains('is-error')).toBe(true);
      expect(statusText).toContain('HTTP 200');
      expect(unhandled).toEqual([]);
    } finally {
      window.removeEventListener('unhandledrejection', onUnhandled);
    }
  });

  it('aborts an in-flight poll on Pause and keeps the status Paused even if the response settles later', async () => {
    const deferred = makeDeferred<Response>();
    let capturedSignal: AbortSignal | undefined;

    globalThis.fetch = vi.fn((_input: RequestInfo | URL, init?: RequestInit) => {
      capturedSignal = init?.signal ?? undefined;
      return deferred.promise;
    }) as typeof fetch;

    await act(async () => {
      root.render(<App autoPoll />);
    });

    expect(capturedSignal).toBeDefined();
    expect(capturedSignal?.aborted).toBe(false);

    const pauseBtn = container.querySelector<HTMLButtonElement>('#poll-pause')!;
    await act(async () => {
      pauseBtn.click();
    });

    expect(capturedSignal?.aborted).toBe(true);
    expect(container.querySelector('#status-text')?.textContent).toContain('Paused');

    // Even if a mock ignores signal and resolves with a valid payload after Pause,
    // the stale poll must not overwrite "Paused" or mutate the store.
    await act(async () => {
      deferred.resolve(
        jsonResponse(
          JSON.stringify({
            sandboxes: [{ job_id: 'job-0000000000000001', state: 'running', runtime: 'rvisor', tenant_id: 1 }],
            summary: { total: 1, pending: 0, placed: 0, running: 1, exited: 0, shard_count: 1 },
          }),
          200,
        ),
      );
      await Promise.resolve();
    });

    const statusBar = container.querySelector('#status-bar');
    const statusText = container.querySelector('#status-text')?.textContent ?? '';
    expect(statusBar?.classList.contains('is-error')).toBe(false);
    expect(statusText).toContain('Paused');
    expect(statusText).not.toContain('Live');
  });

  it('aborts an in-flight poll on unmount without setting an error', async () => {
    let capturedSignal: AbortSignal | undefined;

    globalThis.fetch = vi.fn((_input: RequestInfo | URL, init?: RequestInit) => {
      capturedSignal = init?.signal ?? undefined;
      return new Promise<Response>((_resolve, reject) => {
        init?.signal?.addEventListener('abort', () => {
          reject(new DOMException('Aborted', 'AbortError'));
        });
      });
    }) as typeof fetch;

    await act(async () => {
      root.render(<App autoPoll />);
    });

    expect(capturedSignal).toBeDefined();
    expect(capturedSignal?.aborted).toBe(false);

    await act(async () => {
      root.unmount();
    });

    expect(capturedSignal?.aborted).toBe(true);
  });

  it('aborts an in-flight poll on view switch and ignores its late response', async () => {
    const firstPoll = makeDeferred<Response>();
    const signals: AbortSignal[] = [];

    globalThis.fetch = vi.fn((input: RequestInfo | URL, init?: RequestInit) => {
      const url = typeof input === 'string' ? input : input.toString();
      if (init?.signal) signals.push(init.signal);
      if (url === '/v1/sandboxes') {
        return firstPoll.promise;
      }
      return Promise.resolve(
        jsonResponse(
          JSON.stringify({
            workers: [{ worker_id: 'worker-0000000000001', state: 'ready' }],
            summary: { total: 1, ready: 1, draining: 0, reclaimable: 0 },
          }),
          200,
        ),
      );
    }) as typeof fetch;

    await act(async () => {
      root.render(<App autoPoll />);
    });
    expect(signals.length).toBe(1);
    expect(signals[0].aborted).toBe(false);

    const workersBtn = container.querySelector<HTMLButtonElement>('[data-view="workers"]')!;
    await act(async () => {
      workersBtn.click();
    });
    await act(async () => {
      await Promise.resolve();
    });

    expect(signals[0].aborted).toBe(true);
    expect(container.querySelector('#status-meta')?.textContent).toContain('1 workers');

    // Late resolution of the superseded sandboxes poll must not overwrite Workers status.
    await act(async () => {
      firstPoll.resolve(
        jsonResponse(
          JSON.stringify({
            sandboxes: [{ job_id: 'job-0000000000000001', state: 'running', runtime: 'rvisor', tenant_id: 1 }],
            summary: { total: 1, pending: 0, placed: 0, running: 1, exited: 0, shard_count: 1 },
          }),
          200,
        ),
      );
      await Promise.resolve();
    });

    expect(container.querySelector('#status-meta')?.textContent).toContain('1 workers');
    expect(container.querySelector('#status-bar')?.classList.contains('is-error')).toBe(false);
  });

  it('percent-encodes jobId in sandbox detail fetches', async () => {
    const requestedUrls: string[] = [];
    window.history.replaceState(null, '', '/?id=job-0000000000000001%3Fx%3D1');

    globalThis.fetch = vi.fn(async (input: RequestInfo | URL) => {
      const url = typeof input === 'string' ? input : input.toString();
      requestedUrls.push(url);
      if (url.startsWith('/v1/sandboxes/')) {
        return jsonResponse(JSON.stringify({ error: 'invalid_job_id', message: 'bad id' }), 400);
      }
      return jsonResponse(
        JSON.stringify({
          sandboxes: [],
          summary: { total: 0, pending: 0, placed: 0, running: 0, exited: 0, shard_count: 1 },
        }),
        200,
      );
    }) as typeof fetch;

    await act(async () => {
      root.render(<App autoPoll />);
    });
    await act(async () => {
      await Promise.resolve();
    });

    expect(requestedUrls).toContain('/v1/sandboxes/job-0000000000000001%3Fx%3D1');
  });

  it('follows next_cursor pagination on /v1/sandboxes and derives summary when omitted', async () => {
    const requestedUrls: string[] = [];

    globalThis.fetch = vi.fn(async (input: RequestInfo | URL) => {
      const url = typeof input === 'string' ? input : input.toString();
      requestedUrls.push(url);
      if (url === '/v1/sandboxes') {
        return jsonResponse(
          JSON.stringify({
            sandboxes: [{ job_id: 'job-0000000000000001', state: 'running', runtime: 'rvisor', tenant_id: 1 }],
            next_cursor: 'page-2',
          }),
          200,
        );
      }
      if (url === '/v1/sandboxes?cursor=page-2') {
        return jsonResponse(
          JSON.stringify({
            sandboxes: [{ job_id: 'job-0000000000000002', state: 'stopped', runtime: 'vivid', tenant_id: 1 }],
          }),
          200,
        );
      }
      return jsonResponse(JSON.stringify({ error: 'not_found' }), 404);
    }) as typeof fetch;

    await act(async () => {
      root.render(<App autoPoll />);
    });
    await act(async () => {
      await Promise.resolve();
      await Promise.resolve();
    });

    expect(requestedUrls).toEqual(['/v1/sandboxes', '/v1/sandboxes?cursor=page-2']);
    expect(container.querySelector('#status-meta')?.textContent).toContain('2 sandboxes');
  });
});
