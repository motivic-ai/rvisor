import { Fragment, useEffect, useState, useSyncExternalStore } from 'react';
import {
  buildMetricSeries,
  chooseMemoryUnit,
  computeNiceTicks,
  formatAxisNumber,
  formatCoresValue,
  formatLocalTimeTick,
  formatMemoryValue,
  MIB_BYTES,
  type SeriesPoint,
} from '../sandboxMetrics';
import { SandboxMetricsStore } from '../sandboxMetricsStore';
import type { SandboxMetricsResponse } from '../types';

const VIEW_W = 340;
const VIEW_H = 132;
const PAD_LEFT = 42;
const PAD_RIGHT = 10;
const PAD_TOP = 10;
const PAD_BOTTOM = 22;
const PLOT_W = VIEW_W - PAD_LEFT - PAD_RIGHT;
const PLOT_H = VIEW_H - PAD_TOP - PAD_BOTTOM;

export interface SandboxMetricsChartsProps {
  jobId: string | null;
  t0: string | null;
  t1: string | null;
  attempt: number | null;
}

function segmentExtremes(segments: readonly (readonly SeriesPoint[])[]): {
  min: number;
  max: number;
  count: number;
} {
  let min = Infinity;
  let max = -Infinity;
  let count = 0;
  for (let i = 0; i < segments.length; i++) {
    const seg = segments[i];
    for (let j = 0; j < seg.length; j++) {
      const v = seg[j].v;
      if (v < min) min = v;
      if (v > max) max = v;
      count += 1;
    }
  }
  return { min, max, count };
}

function mapCoord(value: number, min: number, max: number, outMin: number, outMax: number): number {
  if (max <= min) return (outMin + outMax) / 2;
  const ratio = (value - min) / (max - min);
  return outMin + ratio * (outMax - outMin);
}

function renderSegments(
  segments: readonly (readonly SeriesPoint[])[],
  scaleDivisor: number,
  xMin: number,
  xMax: number,
  yMax: number,
  lineClass: string,
  dotClass: string,
  keyPrefix: string,
) {
  return segments.map((seg, idx) => {
    if (seg.length === 0) return null;
    if (seg.length === 1) {
      const cx = mapCoord(seg[0].t, xMin, xMax, PAD_LEFT, PAD_LEFT + PLOT_W);
      const cy = mapCoord(seg[0].v / scaleDivisor, 0, yMax, PAD_TOP + PLOT_H, PAD_TOP);
      return (
        <circle
          key={`${keyPrefix}-pt-${idx}`}
          className={dotClass}
          cx={cx.toFixed(1)}
          cy={cy.toFixed(1)}
          r={2.5}
        />
      );
    }
    const pts = seg
      .map((p) => {
        const x = mapCoord(p.t, xMin, xMax, PAD_LEFT, PAD_LEFT + PLOT_W);
        const y = mapCoord(p.v / scaleDivisor, 0, yMax, PAD_TOP + PLOT_H, PAD_TOP);
        return `${x.toFixed(1)},${y.toFixed(1)}`;
      })
      .join(' ');
    return (
      <polyline
        key={`${keyPrefix}-seg-${idx}`}
        className={lineClass}
        fill="none"
        points={pts}
      />
    );
  });
}

function ChartAxes({
  ticks,
  yMax,
  xMin,
  xMax,
}: {
  ticks: readonly number[];
  yMax: number;
  xMin: number;
  xMax: number;
}) {
  const spanMs = Math.max(0, xMax - xMin);
  const xMid = (xMin + xMax) / 2;
  const xTicks: { x: number; label: string; anchor: 'start' | 'middle' | 'end' }[] = [
    { x: PAD_LEFT, label: formatLocalTimeTick(xMin, spanMs), anchor: 'start' },
    { x: PAD_LEFT + PLOT_W / 2, label: formatLocalTimeTick(xMid, spanMs), anchor: 'middle' },
    { x: PAD_LEFT + PLOT_W, label: formatLocalTimeTick(xMax, spanMs), anchor: 'end' },
  ];

  return (
    <g className="metric-axes" aria-hidden="true">
      {ticks.map((tick) => {
        const y = mapCoord(tick, 0, yMax, PAD_TOP + PLOT_H, PAD_TOP);
        return (
          <Fragment key={`y-${tick}`}>
            <line
              className={tick === 0 ? 'metric-axis-line' : 'metric-grid-line'}
              x1={PAD_LEFT}
              x2={PAD_LEFT + PLOT_W}
              y1={y.toFixed(1)}
              y2={y.toFixed(1)}
            />
            <text
              className="metric-tick-label"
              x={PAD_LEFT - 5}
              y={(y + 3).toFixed(1)}
              textAnchor="end"
            >
              {formatAxisNumber(tick)}
            </text>
          </Fragment>
        );
      })}
      <line
        className="metric-axis-line"
        x1={PAD_LEFT}
        x2={PAD_LEFT}
        y1={PAD_TOP}
        y2={PAD_TOP + PLOT_H}
      />
      {xTicks.map((xt, idx) => (
        <text
          key={`x-${idx}`}
          className="metric-tick-label"
          x={xt.x.toFixed(1)}
          y={VIEW_H - 6}
          textAnchor={xt.anchor}
        >
          {xt.label}
        </text>
      ))}
    </g>
  );
}

function RequestedLine({
  value,
  yMax,
  label,
}: {
  value: number;
  yMax: number;
  label: string;
}) {
  if (!(value > 0) || !Number.isFinite(value)) return null;
  const y = mapCoord(value, 0, yMax, PAD_TOP + PLOT_H, PAD_TOP);
  const labelY = y - PAD_TOP < 12 ? y + 10 : y - 3;
  return (
    <g className="metric-requested" aria-hidden="true">
      <line
        className="metric-req-line"
        x1={PAD_LEFT}
        x2={PAD_LEFT + PLOT_W}
        y1={y.toFixed(1)}
        y2={y.toFixed(1)}
      />
      <text
        className="metric-req-label"
        x={PAD_LEFT + PLOT_W - 2}
        y={labelY.toFixed(1)}
        textAnchor="end"
      >
        {label}
      </text>
    </g>
  );
}

function ReadyMetricsCharts({ data }: { data: SandboxMetricsResponse }) {
  const series = buildMetricSeries(data.points, data.interval_ms);
  const domain = series.timeDomain;
  if (!domain) return null;

  let [xMin, xMax] = domain;
  if (xMin === xMax) {
    xMin -= data.interval_ms;
    xMax += data.interval_ms;
  }

  const reqCores = data.requested.cpu_millis / 1000;
  const cpuStats = segmentExtremes(series.cpuCoresSegments);
  const cpuRawMax = Math.max(cpuStats.count > 0 ? cpuStats.max : 0, reqCores);
  const cpuScale = computeNiceTicks(cpuRawMax, 4);

  const reqBytes = data.requested.memory_mib * MIB_BYTES;
  const memStats = segmentExtremes(series.memoryBytesSegments);
  const peakStats = segmentExtremes(series.memoryPeakBytesSegments);
  const memRawMaxBytes = Math.max(
    memStats.count > 0 ? memStats.max : 0,
    peakStats.count > 0 ? peakStats.max : 0,
    reqBytes,
  );
  const memUnit = chooseMemoryUnit(memRawMaxBytes);
  const memScale = computeNiceTicks(memRawMaxBytes / memUnit.divisor, 4);

  const cpuSummary =
    series.lastCpuCores !== null
      ? `CPU usage in cores: latest ${formatCoresValue(series.lastCpuCores)}, min ${formatCoresValue(cpuStats.min)}, max ${formatCoresValue(cpuStats.max)}, requested ${formatCoresValue(reqCores)} across ${cpuStats.count} intervals.`
      : `CPU usage in cores: no rate samples yet, requested ${formatCoresValue(reqCores)}.`;

  const memSummary =
    series.lastMemoryBytes !== null && series.lastMemoryPeakBytes !== null
      ? `Memory usage in ${memUnit.unit}: latest ${formatMemoryValue(series.lastMemoryBytes, memUnit)}, peak ${formatMemoryValue(series.lastMemoryPeakBytes, memUnit)}, max peak ${formatMemoryValue(peakStats.max, memUnit)}, requested ${formatMemoryValue(reqBytes, memUnit)} across ${memStats.count} samples.`
      : `Memory usage in ${memUnit.unit}: requested ${formatMemoryValue(reqBytes, memUnit)}.`;

  return (
    <div className="metrics-charts">
      <div className="metric-card" data-chart="cpu">
        <div className="metric-card-head">
          <span className="metric-title">CPU (cores)</span>
          <span className="metric-value num" data-metric-last="cpu">
            {series.lastCpuCores !== null ? formatCoresValue(series.lastCpuCores) : '—'}
          </span>
        </div>
        {cpuStats.count === 0 ? (
          <div className="metric-empty-note" role="status">
            Need at least two consecutive samples to compute CPU rate.
          </div>
        ) : (
          <svg
            className="metric-svg"
            viewBox={`0 0 ${VIEW_W} ${VIEW_H}`}
            role="img"
            aria-label={cpuSummary}
          >
            <title>{cpuSummary}</title>
            <ChartAxes ticks={cpuScale.ticks} yMax={cpuScale.max} xMin={xMin} xMax={xMax} />
            <RequestedLine
              value={reqCores}
              yMax={cpuScale.max}
              label={`req ${formatAxisNumber(reqCores)}c`}
            />
            {renderSegments(
              series.cpuCoresSegments,
              1,
              xMin,
              xMax,
              cpuScale.max,
              'metric-line-cpu',
              'metric-dot-cpu',
              'cpu',
            )}
          </svg>
        )}
      </div>

      <div className="metric-card" data-chart="memory">
        <div className="metric-card-head">
          <span className="metric-title">Memory ({memUnit.unit})</span>
          <span className="metric-value num" data-metric-last="memory">
            {series.lastMemoryBytes !== null
              ? formatMemoryValue(series.lastMemoryBytes, memUnit)
              : '—'}
            {series.lastMemoryPeakBytes !== null ? (
              <span className="metric-sub">
                {` · peak ${formatMemoryValue(series.lastMemoryPeakBytes, memUnit)}`}
              </span>
            ) : null}
          </span>
        </div>
        <svg
          className="metric-svg"
          viewBox={`0 0 ${VIEW_W} ${VIEW_H}`}
          role="img"
          aria-label={memSummary}
        >
          <title>{memSummary}</title>
          <ChartAxes ticks={memScale.ticks} yMax={memScale.max} xMin={xMin} xMax={xMax} />
          <RequestedLine
            value={reqBytes / memUnit.divisor}
            yMax={memScale.max}
            label={`req ${formatMemoryValue(reqBytes, memUnit)}`}
          />
          {renderSegments(
            series.memoryPeakBytesSegments,
            memUnit.divisor,
            xMin,
            xMax,
            memScale.max,
            'metric-line-mem-peak',
            'metric-dot-mem-peak',
            'mem-peak',
          )}
          {renderSegments(
            series.memoryBytesSegments,
            memUnit.divisor,
            xMin,
            xMax,
            memScale.max,
            'metric-line-mem',
            'metric-dot-mem',
            'mem',
          )}
        </svg>
      </div>
    </div>
  );
}

export function SandboxMetricsCharts({
  jobId,
  t0,
  t1,
  attempt,
}: SandboxMetricsChartsProps) {
  const [store] = useState<SandboxMetricsStore>(() => new SandboxMetricsStore());
  const snapshot = useSyncExternalStore(store.subscribe, store.getSnapshot);

  useEffect(() => {
    if (jobId === null) {
      store.syncTarget(null);
      return;
    }
    store.syncTarget({ jobId, t0, t1, attempt });
  }, [store, jobId, t0, t1, attempt]);

  useEffect(() => {
    return () => {
      store.dispose();
    };
  }, [store]);

  if (jobId === null) return null;

  return (
    <section className="metrics-section" aria-label="Sandbox metrics">
      {snapshot.status === 'loading' ? (
        <div className="metrics-placeholder" aria-busy="true">
          Loading metrics…
        </div>
      ) : snapshot.status === 'empty' || snapshot.status === 'error' ? (
        <div className="detail-notice metrics-message" role="status">
          {snapshot.message}
        </div>
      ) : snapshot.status === 'ready' && snapshot.data ? (
        <ReadyMetricsCharts data={snapshot.data} />
      ) : null}
    </section>
  );
}
