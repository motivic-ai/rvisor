import { describe, expect, it } from 'vitest';
import type { SandboxMetricsResponse } from '@rvisor/sdk';
import {
  METRICS_EMPTY_MESSAGES,
  buildGapSegments,
  deriveMetricsSeries,
  segmentToPolylinePoints,
} from './metrics';

describe('#1543 sandbox metrics derivation & gap handling', () => {
  it('computes CPU rate in millicores and memory in MiB', () => {
    const resp: SandboxMetricsResponse = {
      job_id: 'job-1',
      attempt: 1,
      status: 'points',
      interval_ms: 1000,
      peaks_sampled: true,
      allocated_cpu_millis: 2000,
      allocated_memory_mib: 1024,
      points: [
        { t_unix_ms: 10_000, cpu_usec_total: 1_000_000, memory_bytes: 256 * 1024 * 1024, memory_peak_bytes: 300 * 1024 * 1024 },
        { t_unix_ms: 11_000, cpu_usec_total: 1_500_000, memory_bytes: 320 * 1024 * 1024, memory_peak_bytes: 384 * 1024 * 1024 },
        { t_unix_ms: 12_000, cpu_usec_total: 2_500_000, memory_bytes: 350 * 1024 * 1024, memory_peak_bytes: 400 * 1024 * 1024 },
      ],
    };

    const derived = deriveMetricsSeries(resp);
    expect(derived).toHaveLength(3);
    expect(derived[0].cpuMillis).toBeNull();
    expect(derived[1].cpuMillis).toBe(500);
    expect(derived[2].cpuMillis).toBe(1000);
    expect(derived[1].memoryMib).toBe(320);
    expect(derived[1].memoryPeakMib).toBe(384);
  });

  it('breaks polyline segments across missed intervals instead of fabricating zeros', () => {
    const resp: SandboxMetricsResponse = {
      job_id: 'job-gap',
      attempt: 1,
      status: 'points',
      interval_ms: 1000,
      peaks_sampled: false,
      allocated_cpu_millis: 2000,
      allocated_memory_mib: 1024,
      points: [
        { t_unix_ms: 1_000, cpu_usec_total: 100_000, memory_bytes: 100 * 1024 * 1024, memory_peak_bytes: 120 * 1024 * 1024 },
        { t_unix_ms: 2_000, cpu_usec_total: 600_000, memory_bytes: 110 * 1024 * 1024, memory_peak_bytes: 120 * 1024 * 1024 },
        // 8-second gap (> 2.2 * 1000ms)
        { t_unix_ms: 10_000, cpu_usec_total: 1_000_000, memory_bytes: 150 * 1024 * 1024, memory_peak_bytes: 180 * 1024 * 1024 },
        { t_unix_ms: 11_000, cpu_usec_total: 1_800_000, memory_bytes: 160 * 1024 * 1024, memory_peak_bytes: 180 * 1024 * 1024 },
      ],
    };

    const derived = deriveMetricsSeries(resp);
    // Point after gap has null CPU rate (not fabricated zero)
    expect(derived[2].cpuMillis).toBeNull();
    expect(derived[3].cpuMillis).toBe(800);

    const memSegments = buildGapSegments(derived, (p) => p.memoryMib, {
      width: 300,
      height: 100,
      maxY: 1024,
      intervalMs: 1000,
    });
    expect(memSegments).toHaveLength(2);
    expect(memSegments[0].points).toHaveLength(2);
    expect(memSegments[1].points).toHaveLength(2);
    expect(segmentToPolylinePoints(memSegments[0])).toContain(',');
  });

  it('defines explicit empty messages for every non-points status', () => {
    expect(METRICS_EMPTY_MESSAGES.never_sampled.title).toMatch(/never sampled/i);
    expect(METRICS_EMPTY_MESSAGES.expired.title).toMatch(/expired/i);
    expect(METRICS_EMPTY_MESSAGES.runtime_has_no_cgroup.title).toMatch(/cgroup/i);
    expect(METRICS_EMPTY_MESSAGES.not_placed.title).toMatch(/not placed/i);
  });
});
