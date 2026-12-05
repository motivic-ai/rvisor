import type { SandboxMetricsPoint, SandboxMetricsResponse, SandboxMetricsStatus } from '@rvisor/sdk';

export interface DerivedMetricsPoint {
  tUnixMs: number;
  cpuMillis: number | null;
  memoryMib: number;
  memoryPeakMib: number;
  gpuUtilPct?: number;
  netMbps?: number;
}

export interface ChartSegment {
  points: Array<{ x: number; y: number }>;
}

export const METRICS_EMPTY_MESSAGES: Record<Exclude<SandboxMetricsStatus, 'points'>, { title: string; detail: string }> = {
  never_sampled: {
    title: 'Never sampled',
    detail: 'The worker has not emitted a cgroup metrics sample for this sandbox yet.',
  },
  expired: {
    title: 'Series expired',
    detail: 'Samples for this sandbox aged out of the worker ring buffer.',
  },
  runtime_has_no_cgroup: {
    title: 'No cgroup telemetry',
    detail: 'This runtime does not expose host cgroup CPU/memory counters.',
  },
  not_placed: {
    title: 'Not placed',
    detail: 'Sandbox is pending placement on a worker; metrics start once scheduled.',
  },
};

const MIB = 1024 * 1024;

/**
 * Derive per-interval CPU rate (millicores) and MiB memory series from #1543 job_series points.
 * Missed intervals (> 2.2 * interval_ms) or counter resets produce a null CPU rate and break
 * polyline segments instead of fabricating zeros.
 */
export function deriveMetricsSeries(
  response: SandboxMetricsResponse,
  extras?: { gpuUtilByTs?: Record<number, number>; netMbpsByTs?: Record<number, number> },
): DerivedMetricsPoint[] {
  const pts = response.points;
  if (!pts.length) return [];

  const gapThresholdMs = Math.max(response.interval_ms * 2.2, 2500);
  const out: DerivedMetricsPoint[] = [];

  for (let i = 0; i < pts.length; i++) {
    const cur: SandboxMetricsPoint = pts[i];
    let cpuMillis: number | null = null;
    if (i > 0) {
      const prev = pts[i - 1];
      const dtMs = cur.t_unix_ms - prev.t_unix_ms;
      const dCpuUsec = cur.cpu_usec_total - prev.cpu_usec_total;
      if (dtMs > 0 && dtMs <= gapThresholdMs && dCpuUsec >= 0) {
        // cpu_usec / (dt_ms * 1000 usec/ms) = cores; * 1000 = millicores => dCpuUsec / dtMs
        cpuMillis = Math.round((dCpuUsec / dtMs) * 10) / 10;
      }
    }
    out.push({
      tUnixMs: cur.t_unix_ms,
      cpuMillis,
      memoryMib: Math.round((cur.memory_bytes / MIB) * 10) / 10,
      memoryPeakMib: Math.round((cur.memory_peak_bytes / MIB) * 10) / 10,
      gpuUtilPct: extras?.gpuUtilByTs?.[cur.t_unix_ms],
      netMbps: extras?.netMbpsByTs?.[cur.t_unix_ms],
    });
  }
  return out;
}

/**
 * Split a numeric time series into gap-preserving SVG polyline segments.
 * Any missing value (`null`/`undefined`) or timestamp gap > `gapThresholdMs` starts a new segment.
 */
export function buildGapSegments(
  points: readonly DerivedMetricsPoint[],
  accessor: (pt: DerivedMetricsPoint) => number | null | undefined,
  opts: {
    width: number;
    height: number;
    padX?: number;
    padY?: number;
    maxY: number;
    intervalMs: number;
  },
): ChartSegment[] {
  if (points.length === 0) return [];
  const padX = opts.padX ?? 8;
  const padY = opts.padY ?? 8;
  const innerW = Math.max(1, opts.width - padX * 2);
  const innerH = Math.max(1, opts.height - padY * 2);
  const minT = points[0].tUnixMs;
  const maxT = points[points.length - 1].tUnixMs;
  const spanT = Math.max(1, maxT - minT);
  const safeMaxY = Math.max(1, opts.maxY);
  const gapThresholdMs = Math.max(opts.intervalMs * 2.2, 2500);

  const segments: ChartSegment[] = [];
  let current: Array<{ x: number; y: number }> = [];
  let prevTs: number | null = null;

  for (const pt of points) {
    const val = accessor(pt);
    const isGap = prevTs !== null && pt.tUnixMs - prevTs > gapThresholdMs;
    if (val === null || val === undefined || Number.isNaN(val)) {
      if (current.length > 0) {
        segments.push({ points: current });
        current = [];
      }
      prevTs = pt.tUnixMs;
      continue;
    }
    if (isGap && current.length > 0) {
      segments.push({ points: current });
      current = [];
    }
    const x = padX + ((pt.tUnixMs - minT) / spanT) * innerW;
    const clamped = Math.max(0, Math.min(safeMaxY, val));
    const y = padY + innerH - (clamped / safeMaxY) * innerH;
    current.push({ x: Math.round(x * 10) / 10, y: Math.round(y * 10) / 10 });
    prevTs = pt.tUnixMs;
  }

  if (current.length > 0) {
    segments.push({ points: current });
  }
  return segments;
}

export function segmentToPolylinePoints(segment: ChartSegment): string {
  return segment.points.map((p) => `${p.x},${p.y}`).join(' ');
}
