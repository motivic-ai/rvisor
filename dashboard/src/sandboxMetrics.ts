import type {
  MetricsNoSamplesReason,
  SandboxMetricPoint,
  SandboxMetricsResponse,
} from './types';

export const MIB_BYTES = 1024 * 1024;
export const GIB_BYTES = 1024 * 1024 * 1024;

export const NO_SAMPLES_REASONS: ReadonlySet<string> = new Set<MetricsNoSamplesReason>([
  'never_sampled',
  'expired',
  'runtime_has_no_cgroup',
  'worker_gone',
]);

export interface SeriesPoint {
  readonly t: number;
  readonly v: number;
}

export interface MetricSeries {
  readonly cpuCoresSegments: readonly (readonly SeriesPoint[])[];
  readonly memoryBytesSegments: readonly (readonly SeriesPoint[])[];
  readonly memoryPeakBytesSegments: readonly (readonly SeriesPoint[])[];
  readonly timeDomain: readonly [number, number] | null;
  readonly lastCpuCores: number | null;
  readonly lastMemoryBytes: number | null;
  readonly lastMemoryPeakBytes: number | null;
}

function isPlainObject(v: unknown): v is Record<string, unknown> {
  return v !== null && typeof v === 'object' && !Array.isArray(v);
}

function isNonNegativeFinite(v: unknown): v is number {
  return typeof v === 'number' && Number.isFinite(v) && v >= 0;
}

export function parseSandboxMetricsResponse(raw: unknown): SandboxMetricsResponse | null {
  if (!isPlainObject(raw)) return null;

  const { attempt, interval_ms, points, requested, no_samples } = raw;

  if (typeof attempt !== 'number' || !Number.isInteger(attempt) || attempt < 0) {
    return null;
  }
  if (typeof interval_ms !== 'number' || !Number.isFinite(interval_ms) || interval_ms <= 0) {
    return null;
  }
  if (!isPlainObject(requested)) return null;
  if (!isNonNegativeFinite(requested.cpu_millis) || !isNonNegativeFinite(requested.memory_mib)) {
    return null;
  }

  let parsedNoSamples: MetricsNoSamplesReason | null;
  if (no_samples === null) {
    parsedNoSamples = null;
  } else if (typeof no_samples === 'string' && NO_SAMPLES_REASONS.has(no_samples)) {
    parsedNoSamples = no_samples as MetricsNoSamplesReason;
  } else {
    return null;
  }

  if (!Array.isArray(points)) return null;

  if (parsedNoSamples !== null) {
    if (points.length !== 0) return null;
    return {
      attempt,
      interval_ms,
      points: [],
      requested: {
        cpu_millis: requested.cpu_millis,
        memory_mib: requested.memory_mib,
      },
      no_samples: parsedNoSamples,
    };
  }

  const validPoints: SandboxMetricPoint[] = [];
  let lastT = -Infinity;

  for (let i = 0; i < points.length; i++) {
    const item = points[i];
    if (!isPlainObject(item)) continue;
    const t = item.t_unix_ms;
    const cpu = item.cpu_usec_total;
    const mem = item.memory_bytes;
    const peak = item.memory_peak_bytes;
    if (
      !isNonNegativeFinite(t) ||
      !isNonNegativeFinite(cpu) ||
      !isNonNegativeFinite(mem) ||
      !isNonNegativeFinite(peak)
    ) {
      continue;
    }
    if (t <= lastT) continue;
    lastT = t;
    validPoints.push({
      t_unix_ms: t,
      cpu_usec_total: cpu,
      memory_bytes: mem,
      memory_peak_bytes: peak,
    });
  }

  if (validPoints.length === 0) return null;

  return {
    attempt,
    interval_ms,
    points: validPoints,
    requested: {
      cpu_millis: requested.cpu_millis,
      memory_mib: requested.memory_mib,
    },
    no_samples: null,
  };
}

export function buildMetricSeries(
  points: readonly SandboxMetricPoint[],
  intervalMs: number,
): MetricSeries {
  if (points.length === 0) {
    return {
      cpuCoresSegments: [],
      memoryBytesSegments: [],
      memoryPeakBytesSegments: [],
      timeDomain: null,
      lastCpuCores: null,
      lastMemoryBytes: null,
      lastMemoryPeakBytes: null,
    };
  }

  const gapLimit = intervalMs > 0 && Number.isFinite(intervalMs) ? intervalMs * 2 : Infinity;
  const first = points[0];

  const cpuCoresSegments: SeriesPoint[][] = [];
  const memoryBytesSegments: SeriesPoint[][] = [[{ t: first.t_unix_ms, v: first.memory_bytes }]];
  const memoryPeakBytesSegments: SeriesPoint[][] = [
    [{ t: first.t_unix_ms, v: first.memory_peak_bytes }],
  ];

  let currentCpuSeg: SeriesPoint[] | null = null;
  let currentMemSeg = memoryBytesSegments[0];
  let currentPeakSeg = memoryPeakBytesSegments[0];

  for (let i = 1; i < points.length; i++) {
    const prev = points[i - 1];
    const curr = points[i];
    const dtMs = curr.t_unix_ms - prev.t_unix_ms;
    if (!Number.isFinite(dtMs) || dtMs <= 0) continue;

    const isGap = dtMs > gapLimit;

    if (isGap) {
      currentMemSeg = [{ t: curr.t_unix_ms, v: curr.memory_bytes }];
      memoryBytesSegments.push(currentMemSeg);
      currentPeakSeg = [{ t: curr.t_unix_ms, v: curr.memory_peak_bytes }];
      memoryPeakBytesSegments.push(currentPeakSeg);
      // Do not compute a rate across a gap; curr becomes the baseline for the next interval.
      currentCpuSeg = null;
      continue;
    }

    currentMemSeg.push({ t: curr.t_unix_ms, v: curr.memory_bytes });
    currentPeakSeg.push({ t: curr.t_unix_ms, v: curr.memory_peak_bytes });

    const dCpuUsec = curr.cpu_usec_total - prev.cpu_usec_total;
    if (dCpuUsec < 0) {
      currentCpuSeg = null;
      continue;
    }

    // cpu_usec_total is microseconds, dtMs is milliseconds: usec / (ms * 1000) = cores.
    const cores = dCpuUsec / (dtMs * 1000);
    if (!Number.isFinite(cores)) {
      currentCpuSeg = null;
      continue;
    }

    if (currentCpuSeg === null) {
      currentCpuSeg = [];
      cpuCoresSegments.push(currentCpuSeg);
    }
    currentCpuSeg.push({ t: curr.t_unix_ms, v: cores });
  }

  const lastPoint = points[points.length - 1];
  const lastCpuSeg = cpuCoresSegments[cpuCoresSegments.length - 1];
  const lastCpuCores =
    lastCpuSeg && lastCpuSeg.length > 0 ? lastCpuSeg[lastCpuSeg.length - 1].v : null;

  return {
    cpuCoresSegments,
    memoryBytesSegments,
    memoryPeakBytesSegments,
    timeDomain: [first.t_unix_ms, lastPoint.t_unix_ms],
    lastCpuCores,
    lastMemoryBytes: lastPoint.memory_bytes,
    lastMemoryPeakBytes: lastPoint.memory_peak_bytes,
  };
}

export function noSamplesMessage(reason: MetricsNoSamplesReason): string {
  switch (reason) {
    case 'never_sampled':
      return 'No measurements: this sandbox has not been sampled yet.';
    case 'expired':
      return 'No measurements: samples for this time range have expired.';
    case 'runtime_has_no_cgroup':
      return 'No measurements: this runtime has no cgroup of its own.';
    case 'worker_gone':
      return 'No measurements: the worker for this attempt is no longer available.';
  }
}

export function metricsErrorMessage(
  status: number,
  reason?: 'invalid' | 'network',
): string {
  if (status === 501) {
    return 'No measurements: metrics are not supported by this API server.';
  }
  if (status === 404) {
    return 'No measurements: metrics were not found for this sandbox.';
  }
  if (reason === 'invalid') {
    return 'Failed to load metrics: the server returned an invalid response.';
  }
  if (status > 0) {
    return `Failed to load metrics (HTTP ${status}).`;
  }
  return 'Failed to load metrics.';
}

export interface MemoryUnit {
  readonly unit: 'MiB' | 'GiB';
  readonly divisor: number;
}

export function chooseMemoryUnit(maxBytes: number): MemoryUnit {
  if (maxBytes >= GIB_BYTES) {
    return { unit: 'GiB', divisor: GIB_BYTES };
  }
  return { unit: 'MiB', divisor: MIB_BYTES };
}

export interface AxisScale {
  readonly max: number;
  readonly ticks: readonly number[];
}

export function computeNiceTicks(rawMax: number, targetIntervals = 4): AxisScale {
  const safeMax = Number.isFinite(rawMax) && rawMax > 0 ? rawMax : 1;
  const roughStep = safeMax / Math.max(1, targetIntervals);
  const mag = 10 ** Math.floor(Math.log10(roughStep));
  const norm = roughStep / mag;

  let stepFactor: number;
  if (norm <= 1) stepFactor = 1;
  else if (norm <= 2) stepFactor = 2;
  else if (norm <= 2.5) stepFactor = 2.5;
  else if (norm <= 5) stepFactor = 5;
  else stepFactor = 10;

  const step = stepFactor * mag;
  const max = Math.ceil(safeMax / step) * step;
  const count = Math.round(max / step);
  const ticks: number[] = [];
  for (let i = 0; i <= count; i++) {
    ticks.push(Number((i * step).toPrecision(10)));
  }
  return { max: ticks[ticks.length - 1], ticks };
}

export function formatAxisNumber(n: number): string {
  if (n === 0) return '0';
  if (Math.abs(n) >= 100) return String(Math.round(n));
  if (Math.abs(n) >= 10) return Number(n.toFixed(1)).toString();
  return Number(n.toFixed(2)).toString();
}

export function formatCoresValue(cores: number): string {
  if (cores >= 10) return `${cores.toFixed(1)} cores`;
  return `${cores.toFixed(2)} cores`;
}

export function formatMemoryValue(bytes: number, unit?: MemoryUnit): string {
  const chosen = unit ?? chooseMemoryUnit(bytes);
  const scaled = bytes / chosen.divisor;
  if (chosen.unit === 'GiB') {
    return `${scaled.toFixed(2)} GiB`;
  }
  return `${scaled >= 100 ? Math.round(scaled) : Number(scaled.toFixed(1))} MiB`;
}

function pad2(n: number): string {
  return n < 10 ? `0${n}` : String(n);
}

export function formatUtcTimeTick(unixMs: number, spanMs: number): string {
  const d = new Date(unixMs);
  const hh = pad2(d.getUTCHours());
  const mm = pad2(d.getUTCMinutes());
  if (spanMs < 10 * 60_000) {
    return `${hh}:${mm}:${pad2(d.getUTCSeconds())}`;
  }
  return `${hh}:${mm}`;
}
