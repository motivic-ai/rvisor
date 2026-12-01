import type {
  MetricsNoSamplesReason,
  SandboxMetricPoint,
  SandboxMetricsResponse,
} from './types';

export const MIB_BYTES = 1024 * 1024;
export const GIB_BYTES = 1024 * 1024 * 1024;
export const MAX_METRIC_POINTS = 720;
export const MAX_DATE_UNIX_MS = 8_640_000_000_000_000;

const DEFAULT_AXIS_SCALE: AxisScale = {
  max: 1,
  ticks: [0, 0.25, 0.5, 0.75, 1],
};
const MIN_SCALE_MAX = 1e-300;
const MAX_TICK_INTERVALS = 20;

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

function isNonNegativeSafeInt(v: unknown): v is number {
  return typeof v === 'number' && Number.isSafeInteger(v) && v >= 0;
}

function isPositiveSafeInt(v: unknown): v is number {
  return typeof v === 'number' && Number.isSafeInteger(v) && v > 0;
}

export function parseSandboxMetricsResponse(raw: unknown): SandboxMetricsResponse | null {
  if (!isPlainObject(raw)) return null;

  const { attempt, interval_ms, points, requested, no_samples } = raw;

  if (!isNonNegativeSafeInt(attempt)) {
    return null;
  }
  if (!isPositiveSafeInt(interval_ms)) {
    return null;
  }
  if (!isPlainObject(requested)) return null;
  if (
    !isNonNegativeSafeInt(requested.cpu_millis) ||
    !isNonNegativeSafeInt(requested.memory_mib)
  ) {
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

  if (!Array.isArray(points) || points.length > MAX_METRIC_POINTS) return null;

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

  if (points.length === 0) return null;

  const validPoints: SandboxMetricPoint[] = [];
  let lastT = -1;

  for (let i = 0; i < points.length; i++) {
    const item = points[i];
    if (!isPlainObject(item)) return null;
    const t = item.t_unix_ms;
    const cpu = item.cpu_usec_total;
    const mem = item.memory_bytes;
    const peak = item.memory_peak_bytes;
    if (
      !isNonNegativeSafeInt(t) ||
      t > MAX_DATE_UNIX_MS ||
      !isNonNegativeSafeInt(cpu) ||
      !isNonNegativeSafeInt(mem) ||
      !isNonNegativeSafeInt(peak)
    ) {
      return null;
    }
    if (t <= lastT) return null;
    lastT = t;
    validPoints.push({
      t_unix_ms: t,
      cpu_usec_total: cpu,
      memory_bytes: mem,
      memory_peak_bytes: peak,
    });
  }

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

  const cpuCoresSegments: SeriesPoint[][] = [];
  const memoryBytesSegments: SeriesPoint[][] = [];
  const memoryPeakBytesSegments: SeriesPoint[][] = [];

  let firstAccepted: SandboxMetricPoint | null = null;
  let lastAccepted: SandboxMetricPoint | null = null;
  let currentCpuSeg: SeriesPoint[] | null = null;
  let currentMemSeg: SeriesPoint[] | null = null;
  let currentPeakSeg: SeriesPoint[] | null = null;

  for (let i = 0; i < points.length; i++) {
    const curr = points[i];
    if (
      !isNonNegativeFinite(curr.t_unix_ms) ||
      !isNonNegativeFinite(curr.cpu_usec_total) ||
      !isNonNegativeFinite(curr.memory_bytes) ||
      !isNonNegativeFinite(curr.memory_peak_bytes)
    ) {
      continue;
    }

    if (lastAccepted === null) {
      firstAccepted = curr;
      lastAccepted = curr;
      currentMemSeg = [{ t: curr.t_unix_ms, v: curr.memory_bytes }];
      memoryBytesSegments.push(currentMemSeg);
      currentPeakSeg = [{ t: curr.t_unix_ms, v: curr.memory_peak_bytes }];
      memoryPeakBytesSegments.push(currentPeakSeg);
      continue;
    }

    const dtMs = curr.t_unix_ms - lastAccepted.t_unix_ms;
    if (!Number.isFinite(dtMs) || dtMs <= 0) continue;

    const prev = lastAccepted;
    lastAccepted = curr;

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

    currentMemSeg!.push({ t: curr.t_unix_ms, v: curr.memory_bytes });
    currentPeakSeg!.push({ t: curr.t_unix_ms, v: curr.memory_peak_bytes });

    const dCpuUsec = curr.cpu_usec_total - prev.cpu_usec_total;
    if (!Number.isFinite(dCpuUsec) || dCpuUsec < 0) {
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

  if (firstAccepted === null || lastAccepted === null) {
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

  const lastCpuSeg = cpuCoresSegments[cpuCoresSegments.length - 1];
  const lastCpuCores =
    lastCpuSeg && lastCpuSeg.length > 0 ? lastCpuSeg[lastCpuSeg.length - 1].v : null;

  return {
    cpuCoresSegments,
    memoryBytesSegments,
    memoryPeakBytesSegments,
    timeDomain: [firstAccepted.t_unix_ms, lastAccepted.t_unix_ms],
    lastCpuCores,
    lastMemoryBytes: lastAccepted.memory_bytes,
    lastMemoryPeakBytes: lastAccepted.memory_peak_bytes,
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
  reason?: 'invalid' | 'network' | 'attempt_mismatch',
): string {
  if (status === 501) {
    return 'No measurements: metrics are not supported by this API server.';
  }
  if (status === 404) {
    return 'No measurements: metrics were not found for this sandbox.';
  }
  if (reason === 'attempt_mismatch') {
    return 'Failed to load metrics: the server returned a different attempt than requested.';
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
  if (Number.isFinite(maxBytes) && maxBytes >= GIB_BYTES) {
    return { unit: 'GiB', divisor: GIB_BYTES };
  }
  return { unit: 'MiB', divisor: MIB_BYTES };
}

export interface AxisScale {
  readonly max: number;
  readonly ticks: readonly number[];
}

export function computeNiceTicks(rawMax: number, targetIntervals = 4): AxisScale {
  if (!Number.isFinite(rawMax) || rawMax < MIN_SCALE_MAX) {
    return DEFAULT_AXIS_SCALE;
  }

  const intervals =
    Number.isFinite(targetIntervals) && targetIntervals >= 1
      ? Math.min(MAX_TICK_INTERVALS, Math.floor(targetIntervals))
      : 4;

  const roughStep = rawMax / intervals;
  const exp = Math.floor(Math.log10(roughStep));
  const mag = 10 ** exp;
  const norm = roughStep / mag;

  let stepFactor: number;
  if (norm <= 1) stepFactor = 1;
  else if (norm <= 2) stepFactor = 2;
  else if (norm <= 2.5) stepFactor = 2.5;
  else if (norm <= 5) stepFactor = 5;
  else stepFactor = 10;

  const step = stepFactor * mag;
  const count = Number.isFinite(step) && step > 0 ? Math.ceil(rawMax / step) : Number.NaN;
  const niceMax = Number.isFinite(count) ? count * step : Number.NaN;

  if (
    !Number.isFinite(mag) ||
    mag <= 0 ||
    !Number.isFinite(step) ||
    step <= 0 ||
    !Number.isFinite(count) ||
    count < 1 ||
    count > MAX_TICK_INTERVALS + 2 ||
    !Number.isFinite(niceMax) ||
    niceMax <= 0
  ) {
    const q = rawMax / intervals;
    if (!Number.isFinite(q) || q <= 0) {
      return DEFAULT_AXIS_SCALE;
    }
    const fallbackTicks: number[] = [];
    for (let i = 0; i < intervals; i++) {
      fallbackTicks.push(i * q);
    }
    fallbackTicks.push(rawMax);
    return { max: rawMax, ticks: fallbackTicks };
  }

  const ticks: number[] = [];
  for (let i = 0; i <= count; i++) {
    const val = Number((i * step).toPrecision(10));
    if (!Number.isFinite(val)) {
      const q = rawMax / intervals;
      const fallbackTicks: number[] = [];
      for (let j = 0; j < intervals; j++) {
        fallbackTicks.push(j * q);
      }
      fallbackTicks.push(rawMax);
      return { max: rawMax, ticks: fallbackTicks };
    }
    ticks.push(val);
  }
  const top = ticks[ticks.length - 1];
  return Number.isFinite(top) && top > 0 ? { max: top, ticks } : DEFAULT_AXIS_SCALE;
}

export function formatAxisNumber(n: number): string {
  if (!Number.isFinite(n) || n === 0) return '0';
  if (Math.abs(n) >= 1e15) return n.toExponential(1);
  if (Math.abs(n) >= 100) return String(Math.round(n));
  if (Math.abs(n) >= 10) return Number(n.toFixed(1)).toString();
  return Number(n.toFixed(2)).toString();
}

export function formatCoresValue(cores: number): string {
  if (!Number.isFinite(cores)) return '—';
  if (cores >= 1e15) return `${cores.toExponential(1)} cores`;
  if (cores >= 10) return `${cores.toFixed(1)} cores`;
  return `${cores.toFixed(2)} cores`;
}

export function formatMemoryValue(bytes: number, unit?: MemoryUnit): string {
  if (!Number.isFinite(bytes)) return '—';
  const chosen = unit ?? chooseMemoryUnit(bytes);
  const scaled = bytes / chosen.divisor;
  if (!Number.isFinite(scaled)) return '—';
  if (scaled >= 1e15) return `${scaled.toExponential(1)} ${chosen.unit}`;
  if (chosen.unit === 'GiB') {
    return `${scaled.toFixed(2)} GiB`;
  }
  return `${scaled >= 100 ? Math.round(scaled) : Number(scaled.toFixed(1))} MiB`;
}

function pad2(n: number): string {
  return n < 10 ? `0${n}` : String(n);
}

export function formatUtcTimeTick(unixMs: number, spanMs: number): string {
  if (!Number.isFinite(unixMs)) return '—';
  const d = new Date(unixMs);
  if (Number.isNaN(d.getTime())) return '—';
  const hh = pad2(d.getUTCHours());
  const mm = pad2(d.getUTCMinutes());
  if (Number.isFinite(spanMs) && spanMs < 10 * 60_000) {
    return `${hh}:${mm}:${pad2(d.getUTCSeconds())}`;
  }
  return `${hh}:${mm}`;
}
