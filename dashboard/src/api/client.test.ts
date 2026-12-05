import { describe, expect, it, vi } from 'vitest';
import { LiveDashboardApi } from './client';

function jsonResponse(body: unknown, status = 200): Response {
  return new Response(JSON.stringify(body), {
    status,
    headers: { 'content-type': 'application/json' },
  });
}

describe('LiveDashboardApi (@rvisor/sdk adapter)', () => {
  it('wires listSandboxes, snapshotJob (with opt-in gpu), rollbackJob, exportJobImage, diffJob, and getJobMetrics through @rvisor/sdk', async () => {
    const calls: Array<{ url: string; method: string; body?: string }> = [];
    const mockFetch = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
      const url = typeof input === 'string' ? input : input.toString();
      const method = init?.method ?? 'GET';
      const body = typeof init?.body === 'string' ? init.body : undefined;
      calls.push({ url, method, body });

      if (url.includes('/v1/jobs/job-42/snapshot')) {
        return jsonResponse({
          id: 'snap-99',
          job_id: 'job-42',
          mode: 'fork',
          gpu: true,
          gpu_meta: {
            vendor: 'nvidia',
            gpu_class: 'h100-sxm5-80gb',
            driver_version: '560.35.03',
            compute_capability: '9.0',
            runtime_version: 'cuda-12.6',
          },
          size_bytes: 1024,
          created_unix_ms: 1700000000000,
        });
      }
      if (url.includes('/v1/jobs/job-42/rollback')) {
        return jsonResponse({
          job_id: 'job-42',
          snapshot_id: 'snap-99',
          sandbox_epoch: 2,
          restored_gpu: true,
        });
      }
      if (url.includes('/v1/jobs/job-42/image')) {
        return jsonResponse({
          name: 'my-export',
          image_id: 'img-99',
          labels: {},
          created_unix_ms: 1700000001000,
          updated_unix_ms: 1700000001000,
        });
      }
      if (url.includes('/v1/jobs/job-42/diff')) {
        return jsonResponse({
          job_id: 'job-42',
          added: [],
          modified: [],
          deleted: [],
          total_delta_bytes: 0,
          patch_truncated: false,
        });
      }
      if (url.includes('/v1/jobs/job-42/metrics')) {
        return jsonResponse({
          job_id: 'job-42',
          attempt: 1,
          status: 'points',
          interval_ms: 1000,
          peaks_sampled: true,
          allocated_cpu_millis: 2000,
          allocated_memory_mib: 2048,
          points: [],
        });
      }
      return jsonResponse({
        items: [],
        summary: { total: 0, pending: 0, running: 0, stopped: 0, exited: 0 },
      });
    });

    const api = new LiveDashboardApi({
      baseUrl: 'http://api.test:8080',
      apiKey: 'test-token',
      fetch: mockFetch as unknown as typeof fetch,
    });

    const list = await api.listSandboxes();
    expect(list.summary.total).toBe(0);

    const snap = await api.snapshotJob('job-42', { mode: 'fork', name: 'ckpt', gpu: true });
    expect(snap.id).toBe('snap-99');
    expect(snap.job_id).toBe('job-42');
    expect(snap.gpu).toBe(true);
    expect(snap.gpu_meta?.gpu_class).toBe('h100-sxm5-80gb');
    expect(JSON.parse(calls[1].body ?? '{}')).toEqual({ mode: 'fork', name: 'ckpt', gpu: true });

    const rb = await api.rollbackJob('job-42', 'snap-99');
    expect(rb.restored_gpu).toBe(true);

    const img = await api.exportJobImage('job-42', { name: 'my-export' });
    expect(img.image_id).toBe('img-99');

    const diff = await api.diffJob('job-42');
    expect(diff.total_delta_bytes).toBe(0);

    const metrics = await api.getJobMetrics('job-42');
    expect(metrics.response.peaks_sampled).toBe(true);
    expect(api.getAttachWebSocketUrl('job-42')).toBe('ws://api.test:8080/v1/jobs/job-42/attach');
  });

  it('refuses reserved rvisor.* namespaces locally before issuing network requests', async () => {
    const mockFetch = vi.fn();
    const api = new LiveDashboardApi({
      baseUrl: 'http://api.test:8080',
      fetch: mockFetch as unknown as typeof fetch,
    });

    await expect(api.listDataObjects('rvisor.internal')).rejects.toThrow(/reserved/i);
    expect(mockFetch).not.toHaveBeenCalled();
  });

  it('wires PUT /v1/secrets/{name} and POST /v1/workers/{id}/drain cleanly', async () => {
    const mockFetch = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
      const url = typeof input === 'string' ? input : input.toString();
      if (url.includes('/v1/secrets/API_KEY') && init?.method === 'PUT') {
        return jsonResponse({
          name: 'API_KEY',
          version: 1,
          allowed_hosts: ['api.example.com'],
          created_unix_ms: 1700000000000,
          updated_unix_ms: 1700000000000,
        });
      }
      if (url.includes('/v1/workers/wrk-1/drain') && init?.method === 'POST') {
        return jsonResponse({ id: 'wrk-1', state: 'draining' });
      }
      return jsonResponse({}, 404);
    });

    const api = new LiveDashboardApi({
      baseUrl: 'http://api.test:8080',
      fetch: mockFetch as unknown as typeof fetch,
    });

    const meta = await api.putSecret('API_KEY', { value: 'super-secret', allowed_hosts: ['api.example.com'] });
    expect(meta.name).toBe('API_KEY');
    expect((meta as unknown as Record<string, unknown>).value).toBeUndefined();

    const worker = await api.drainWorker('wrk-1');
    expect(worker.state).toBe('draining');
  });
});
