import { describe, expect, it } from 'vitest';
import {
  buildMetricSeries,
  chooseMemoryUnit,
  computeNiceTicks,
  formatUtcTimeTick,
  GIB_BYTES,
  MAX_DATE_UNIX_MS,
  MAX_METRIC_POINTS,
  MIB_BYTES,
  parseSandboxMetricsResponse,
} from './sandboxMetrics';
import type { MetricsNoSamplesReason, SandboxMetricPoint } from './types';

function makeValidPayload(overrides: Record<string, unknown> = {}): Record<string, unknown> {
  return {
    attempt: 1,
    interval_ms: 10_000,
    points: [
      {
        t_unix_ms: 1_764_580_800_000,
        cpu_usec_total: 0,
        memory_bytes: 128 * MIB_BYTES,
        memory_peak_bytes: 160 * MIB_BYTES,
      },
      {
        t_unix_ms: 1_764_580_810_000,
        cpu_usec_total: 5_000_000,
        memory_bytes: 140 * MIB_BYTES,
        memory_peak_bytes: 160 * MIB_BYTES,
      },
    ],
    requested: { cpu_millis: 1000, memory_mib: 512 },
    no_samples: null,
    ...overrides,
  };
}

describe('parseSandboxMetricsResponse', () => {
  it('accepts a valid response with samples', () => {
    const parsed = parseSandboxMetricsResponse(makeValidPayload());
    expect(parsed).not.toBeNull();
    expect(parsed?.attempt).toBe(1);
    expect(parsed?.interval_ms).toBe(10_000);
    expect(parsed?.no_samples).toBeNull();
    expect(parsed?.points).toHaveLength(2);
    expect(parsed?.requested).toEqual({ cpu_millis: 1000, memory_mib: 512 });
  });

  it('accepts all four no_samples reasons when points is empty', () => {
    const reasons: MetricsNoSamplesReason[] = [
      'never_sampled',
      'expired',
      'runtime_has_no_cgroup',
      'worker_gone',
    ];
    for (const reason of reasons) {
      const parsed = parseSandboxMetricsResponse(
        makeValidPayload({ no_samples: reason, points: [] }),
      );
      expect(parsed).not.toBeNull();
      expect(parsed?.no_samples).toBe(reason);
      expect(parsed?.points).toEqual([]);
    }
  });

  it('rejects unknown no_samples values or non-empty points with no_samples', () => {
    expect(parseSandboxMetricsResponse(makeValidPayload({ no_samples: 'unknown_reason', points: [] }))).toBeNull();
    expect(parseSandboxMetricsResponse(makeValidPayload({ no_samples: 'expired' }))).toBeNull();
    expect(parseSandboxMetricsResponse(makeValidPayload({ no_samples: undefined }))).toBeNull();
  });

  it('rejects invalid top-level shapes, attempt, interval_ms, requested fields, and unsafe integers', () => {
    expect(parseSandboxMetricsResponse(null)).toBeNull();
    expect(parseSandboxMetricsResponse([])).toBeNull();
    expect(parseSandboxMetricsResponse('text')).toBeNull();
    expect(parseSandboxMetricsResponse(makeValidPayload({ attempt: -1 }))).toBeNull();
    expect(parseSandboxMetricsResponse(makeValidPayload({ attempt: 1.5 }))).toBeNull();
    expect(parseSandboxMetricsResponse(makeValidPayload({ attempt: 2 ** 53 }))).toBeNull();
    expect(parseSandboxMetricsResponse(makeValidPayload({ interval_ms: 0 }))).toBeNull();
    expect(parseSandboxMetricsResponse(makeValidPayload({ interval_ms: -5000 }))).toBeNull();
    expect(parseSandboxMetricsResponse(makeValidPayload({ interval_ms: 1.5 }))).toBeNull();
    expect(parseSandboxMetricsResponse(makeValidPayload({ interval_ms: 2 ** 53 }))).toBeNull();
    expect(parseSandboxMetricsResponse(makeValidPayload({ interval_ms: Number.NaN }))).toBeNull();
    expect(parseSandboxMetricsResponse(makeValidPayload({ requested: null }))).toBeNull();
    expect(
      parseSandboxMetricsResponse(
        makeValidPayload({ requested: { cpu_millis: -1, memory_mib: 512 } }),
      ),
    ).toBeNull();
    expect(
      parseSandboxMetricsResponse(
        makeValidPayload({ requested: { cpu_millis: 1000, memory_mib: 1e308 } }),
      ),
    ).toBeNull();
    expect(
      parseSandboxMetricsResponse(
        makeValidPayload({ requested: { cpu_millis: 1.5, memory_mib: 512 } }),
      ),
    ).toBeNull();
    expect(parseSandboxMetricsResponse(makeValidPayload({ points: 'not-array' }))).toBeNull();
  });

  it('enforces the 720-point cap and JavaScript Date bounds on t_unix_ms', () => {
    const makeSeries = (count: number) =>
      Array.from({ length: count }, (_, i) => ({
        t_unix_ms: 1_764_580_800_000 + i * 10_000,
        cpu_usec_total: i * 1_000_000,
        memory_bytes: 64 * MIB_BYTES,
        memory_peak_bytes: 64 * MIB_BYTES,
      }));

    expect(parseSandboxMetricsResponse(makeValidPayload({ points: makeSeries(MAX_METRIC_POINTS) }))).not.toBeNull();
    expect(
      parseSandboxMetricsResponse(makeValidPayload({ points: makeSeries(MAX_METRIC_POINTS + 1) })),
    ).toBeNull();

    expect(
      parseSandboxMetricsResponse(
        makeValidPayload({
          points: [
            {
              t_unix_ms: MAX_DATE_UNIX_MS,
              cpu_usec_total: 0,
              memory_bytes: 1024,
              memory_peak_bytes: 1024,
            },
          ],
        }),
      ),
    ).not.toBeNull();
    expect(
      parseSandboxMetricsResponse(
        makeValidPayload({
          points: [
            {
              t_unix_ms: MAX_DATE_UNIX_MS + 1,
              cpu_usec_total: 0,
              memory_bytes: 1024,
              memory_peak_bytes: 1024,
            },
          ],
        }),
      ),
    ).toBeNull();
  });

  it('rejects the whole response on corrupt points, counters above 2^53 - 1, or out-of-order/duplicate timestamps', () => {
    const valid = {
      t_unix_ms: 10_000,
      cpu_usec_total: 100,
      memory_bytes: 10,
      memory_peak_bytes: 12,
    };
    const nextValid = {
      t_unix_ms: 20_000,
      cpu_usec_total: 200,
      memory_bytes: 12,
      memory_peak_bytes: 14,
    };

    // Counter above 2^53 - 1 invalidates the whole response.
    expect(
      parseSandboxMetricsResponse(
        makeValidPayload({
          points: [
            valid,
            { t_unix_ms: 20_000, cpu_usec_total: 2 ** 53, memory_bytes: 12, memory_peak_bytes: 14 },
          ],
        }),
      ),
    ).toBeNull();
    expect(
      parseSandboxMetricsResponse(
        makeValidPayload({
          points: [
            valid,
            { t_unix_ms: 20_000, cpu_usec_total: 200, memory_bytes: 2 ** 53 + 2, memory_peak_bytes: 14 },
          ],
        }),
      ),
    ).toBeNull();

    // Corrupt point (non-object, NaN, Infinity, negative, fractional) is never dropped silently.
    for (const badPoint of [
      'garbage',
      { t_unix_ms: Number.NaN, cpu_usec_total: 0, memory_bytes: 1, memory_peak_bytes: 1 },
      { t_unix_ms: 20_000, cpu_usec_total: Number.POSITIVE_INFINITY, memory_bytes: 10, memory_peak_bytes: 12 },
      { t_unix_ms: 20_000, cpu_usec_total: 200, memory_bytes: -5, memory_peak_bytes: 12 },
      { t_unix_ms: 20_000, cpu_usec_total: 200.5, memory_bytes: 10, memory_peak_bytes: 12 },
    ]) {
      expect(parseSandboxMetricsResponse(makeValidPayload({ points: [valid, badPoint] }))).toBeNull();
    }

    // Out-of-order and duplicate timestamps are refused.
    expect(
      parseSandboxMetricsResponse(
        makeValidPayload({
          points: [
            valid,
            nextValid,
            { t_unix_ms: 15_000, cpu_usec_total: 250, memory_bytes: 10, memory_peak_bytes: 12 },
          ],
        }),
      ),
    ).toBeNull();
    expect(
      parseSandboxMetricsResponse(
        makeValidPayload({
          points: [
            valid,
            nextValid,
            { t_unix_ms: 20_000, cpu_usec_total: 260, memory_bytes: 10, memory_peak_bytes: 12 },
          ],
        }),
      ),
    ).toBeNull();

    // Empty points with no_samples === null is refused.
    expect(parseSandboxMetricsResponse(makeValidPayload({ points: [] }))).toBeNull();
  });
});

describe('buildMetricSeries', () => {
  it('converts cpu_usec_total deltas over t_unix_ms into cores and omits rate for first point', () => {
    const points: SandboxMetricPoint[] = [
      { t_unix_ms: 0, cpu_usec_total: 1_000_000, memory_bytes: 100 * MIB_BYTES, memory_peak_bytes: 110 * MIB_BYTES },
      // +10_000_000 usec over 10_000 ms => 1.0 core
      { t_unix_ms: 10_000, cpu_usec_total: 11_000_000, memory_bytes: 120 * MIB_BYTES, memory_peak_bytes: 130 * MIB_BYTES },
      // +2_500_000 usec over 10_000 ms => 0.25 core
      { t_unix_ms: 20_000, cpu_usec_total: 13_500_000, memory_bytes: 115 * MIB_BYTES, memory_peak_bytes: 130 * MIB_BYTES },
      // +4_000_000 usec over 2_000 ms => 2.0 cores
      { t_unix_ms: 22_000, cpu_usec_total: 17_500_000, memory_bytes: 140 * MIB_BYTES, memory_peak_bytes: 150 * MIB_BYTES },
    ];

    const series = buildMetricSeries(points, 10_000);
    expect(series.cpuCoresSegments).toHaveLength(1);
    expect(series.cpuCoresSegments[0]).toEqual([
      { t: 10_000, v: 1.0 },
      { t: 20_000, v: 0.25 },
      { t: 22_000, v: 2.0 },
    ]);
    expect(series.lastCpuCores).toBe(2.0);
    expect(series.memoryBytesSegments).toHaveLength(1);
    expect(series.memoryBytesSegments[0]).toHaveLength(4);
    expect(series.memoryPeakBytesSegments).toHaveLength(1);
    expect(series.memoryPeakBytesSegments[0]).toHaveLength(4);
    expect(series.lastMemoryBytes).toBe(140 * MIB_BYTES);
    expect(series.lastMemoryPeakBytes).toBe(150 * MIB_BYTES);
    expect(series.timeDomain).toEqual([0, 22_000]);
  });

  it('splits segments on gaps strictly longer than 2 * interval_ms and keeps dt === 2 * interval_ms connected', () => {
    const points: SandboxMetricPoint[] = [
      { t_unix_ms: 0, cpu_usec_total: 0, memory_bytes: 100, memory_peak_bytes: 120 },
      // dt = 20_000 === 2 * 10_000: NOT a gap
      { t_unix_ms: 20_000, cpu_usec_total: 10_000_000, memory_bytes: 110, memory_peak_bytes: 120 },
      // dt = 20_001 > 2 * 10_000: GAP
      { t_unix_ms: 40_001, cpu_usec_total: 25_000_000, memory_bytes: 120, memory_peak_bytes: 130 },
      // dt = 10_000: resumes in second segment
      { t_unix_ms: 50_001, cpu_usec_total: 30_000_000, memory_bytes: 125, memory_peak_bytes: 135 },
    ];

    const series = buildMetricSeries(points, 10_000);
    expect(series.memoryBytesSegments).toEqual([
      [
        { t: 0, v: 100 },
        { t: 20_000, v: 110 },
      ],
      [
        { t: 40_001, v: 120 },
        { t: 50_001, v: 125 },
      ],
    ]);
    expect(series.memoryPeakBytesSegments).toHaveLength(2);
    // No smeared CPU rate across the gap at t=40_001; t=40_001 acts as baseline for t=50_001.
    expect(series.cpuCoresSegments).toEqual([
      [{ t: 20_000, v: 0.5 }],
      [{ t: 50_001, v: 0.5 }],
    ]);
  });

  it('starts a new CPU segment on counter decrease and yields no negative rate', () => {
    const points: SandboxMetricPoint[] = [
      { t_unix_ms: 0, cpu_usec_total: 0, memory_bytes: 100, memory_peak_bytes: 100 },
      { t_unix_ms: 10_000, cpu_usec_total: 8_000_000, memory_bytes: 110, memory_peak_bytes: 110 },
      { t_unix_ms: 20_000, cpu_usec_total: 16_000_000, memory_bytes: 120, memory_peak_bytes: 120 },
      // Counter resets downward without a time gap
      { t_unix_ms: 30_000, cpu_usec_total: 1_000_000, memory_bytes: 125, memory_peak_bytes: 125 },
      { t_unix_ms: 40_000, cpu_usec_total: 6_000_000, memory_bytes: 130, memory_peak_bytes: 130 },
    ];

    const series = buildMetricSeries(points, 10_000);
    expect(series.cpuCoresSegments).toEqual([
      [
        { t: 10_000, v: 0.8 },
        { t: 20_000, v: 0.8 },
      ],
      [{ t: 40_000, v: 0.5 }],
    ]);
    // Verify no negative rates exist anywhere.
    for (const seg of series.cpuCoresSegments) {
      for (const pt of seg) {
        expect(pt.v).toBeGreaterThanOrEqual(0);
      }
    }
    // Memory gauge stays continuous across a CPU counter reset.
    expect(series.memoryBytesSegments).toHaveLength(1);
    expect(series.memoryBytesSegments[0]).toHaveLength(5);
  });

  it('handles a single point cleanly', () => {
    const points: SandboxMetricPoint[] = [
      { t_unix_ms: 100_000, cpu_usec_total: 500_000, memory_bytes: 64 * MIB_BYTES, memory_peak_bytes: 80 * MIB_BYTES },
    ];
    const series = buildMetricSeries(points, 10_000);
    expect(series.cpuCoresSegments).toEqual([]);
    expect(series.lastCpuCores).toBeNull();
    expect(series.memoryBytesSegments).toEqual([[{ t: 100_000, v: 64 * MIB_BYTES }]]);
    expect(series.memoryPeakBytesSegments).toEqual([[{ t: 100_000, v: 80 * MIB_BYTES }]]);
    expect(series.lastMemoryBytes).toBe(64 * MIB_BYTES);
    expect(series.lastMemoryPeakBytes).toBe(80 * MIB_BYTES);
    expect(series.timeDomain).toEqual([100_000, 100_000]);
  });

  it('handles an empty point list cleanly', () => {
    const series = buildMetricSeries([], 10_000);
    expect(series.cpuCoresSegments).toEqual([]);
    expect(series.memoryBytesSegments).toEqual([]);
    expect(series.memoryPeakBytesSegments).toEqual([]);
    expect(series.timeDomain).toBeNull();
    expect(series.lastCpuCores).toBeNull();
    expect(series.lastMemoryBytes).toBeNull();
    expect(series.lastMemoryPeakBytes).toBeNull();
  });

  it('chooses MiB below 2^30 bytes and GiB at or above 2^30 bytes', () => {
    expect(chooseMemoryUnit(GIB_BYTES - 1)).toEqual({ unit: 'MiB', divisor: MIB_BYTES });
    expect(chooseMemoryUnit(GIB_BYTES)).toEqual({ unit: 'GiB', divisor: GIB_BYTES });
    expect(chooseMemoryUnit(2 * GIB_BYTES)).toEqual({ unit: 'GiB', divisor: GIB_BYTES });
  });

  it('compares against the last accepted point and derives timeDomain from accepted points on unsorted or duplicate timestamps', () => {
    const points: SandboxMetricPoint[] = [
      { t_unix_ms: 10_000, cpu_usec_total: 0, memory_bytes: 100, memory_peak_bytes: 110 },
      { t_unix_ms: 20_000, cpu_usec_total: 5_000_000, memory_bytes: 120, memory_peak_bytes: 130 },
      // Out-of-order point: must be ignored and must not become baseline for t=30_000
      { t_unix_ms: 15_000, cpu_usec_total: 2_000_000, memory_bytes: 999, memory_peak_bytes: 999 },
      // Duplicate timestamp: must be ignored and must not become baseline for t=30_000
      { t_unix_ms: 20_000, cpu_usec_total: 6_000_000, memory_bytes: 888, memory_peak_bytes: 888 },
      // Must compare against lastAccepted (t=20_000, cpu=5_000_000) -> +10_000_000 / 10_000ms = 1.0 core
      { t_unix_ms: 30_000, cpu_usec_total: 15_000_000, memory_bytes: 140, memory_peak_bytes: 150 },
      // Trailing out-of-order point: must NOT corrupt timeDomain or lastMemory*
      { t_unix_ms: 25_000, cpu_usec_total: 99_000_000, memory_bytes: 777, memory_peak_bytes: 777 },
    ];

    const series = buildMetricSeries(points, 10_000);
    expect(series.cpuCoresSegments).toEqual([
      [
        { t: 20_000, v: 0.5 },
        { t: 30_000, v: 1.0 },
      ],
    ]);
    expect(series.memoryBytesSegments).toEqual([
      [
        { t: 10_000, v: 100 },
        { t: 20_000, v: 120 },
        { t: 30_000, v: 140 },
      ],
    ]);
    expect(series.timeDomain).toEqual([10_000, 30_000]);
    expect(series.lastCpuCores).toBe(1.0);
    expect(series.lastMemoryBytes).toBe(140);
    expect(series.lastMemoryPeakBytes).toBe(150);
  });

  it('handles computeNiceTicks safely for non-finite, zero, negative, subnormal, and huge maxima', () => {
    const fixedScale = { max: 1, ticks: [0, 0.25, 0.5, 0.75, 1] };
    for (const bad of [
      Number.NaN,
      Number.POSITIVE_INFINITY,
      Number.NEGATIVE_INFINITY,
      0,
      -10,
      Number.MIN_VALUE, // 5e-324 subnormal
      2 ** -1023,
      1e-308,
    ]) {
      expect(computeNiceTicks(bad)).toEqual(fixedScale);
    }

    for (const huge of [1.6e308, Number.MAX_VALUE]) {
      const scale = computeNiceTicks(huge, 4);
      expect(Number.isFinite(scale.max)).toBe(true);
      expect(scale.max).toBeGreaterThan(0);
      expect(scale.ticks.length).toBeGreaterThanOrEqual(2);
      expect(scale.ticks.length).toBeLessThanOrEqual(25);
      for (const tick of scale.ticks) {
        expect(Number.isFinite(tick)).toBe(true);
      }
    }

    const clamped = computeNiceTicks(10, 1_000_000);
    expect(clamped.ticks.length).toBeLessThanOrEqual(25);
    expect(Number.isFinite(clamped.max)).toBe(true);
  });

  it('labels the time axis in UTC, like the time range above it, and handles invalid dates safely', () => {
    const t = Date.UTC(2026, 11, 1, 20, 5, 9);
    expect(formatUtcTimeTick(t, 60 * 60_000)).toBe('20:05');
    expect(formatUtcTimeTick(t, 5 * 60_000)).toBe('20:05:09');
    expect(formatUtcTimeTick(MAX_DATE_UNIX_MS + 1, 60_000)).toBe('—');
    expect(formatUtcTimeTick(Number.NaN, 60_000)).toBe('—');
  });
});
