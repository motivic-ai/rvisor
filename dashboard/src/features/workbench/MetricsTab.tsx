import { useEffect, useMemo, useState } from 'react';
import type { DashboardApi, MetricsOverlay } from '../../api/types';
import {
  METRICS_EMPTY_MESSAGES,
  buildGapSegments,
  deriveMetricsSeries,
  segmentToPolylinePoints,
} from '../../utils/metrics';

interface MetricsTabProps {
  api: DashboardApi;
  jobId: string;
}

interface MetricChartCardProps {
  title: string;
  unit: string;
  latestText: string;
  stroke: string;
  secondaryStroke?: string;
  secondaryLabel?: string;
  segments: ReturnType<typeof buildGapSegments>;
  secondarySegments?: ReturnType<typeof buildGapSegments>;
  maxYLabel: string;
}

function MetricChartCard({
  title,
  unit,
  latestText,
  stroke,
  secondaryStroke,
  secondaryLabel,
  segments,
  secondarySegments,
  maxYLabel,
}: MetricChartCardProps) {
  return (
    <div className="card">
      <div className="flex-between">
        <div>
          <h3 className="card-title">{title}</h3>
          <span className="mono text-muted" style={{ fontSize: 11 }}>
            scale 0–{maxYLabel} {unit}
          </span>
        </div>
        <div className="flex-row">
          {secondaryLabel && (
            <span className="badge" style={{ color: secondaryStroke }}>
              {secondaryLabel}
            </span>
          )}
          <span className="mono" style={{ fontSize: 15, fontWeight: 600, color: stroke }}>
            {latestText}
          </span>
        </div>
      </div>

      <svg
        viewBox="0 0 360 110"
        width="100%"
        height="110"
        role="img"
        aria-label={`${title} telemetry chart`}
        style={{ background: '#040406', borderRadius: 6, border: '1px solid var(--border-subtle)' }}
      >
        <line x1="8" y1="28" x2="352" y2="28" stroke="rgba(255,255,255,0.06)" strokeDasharray="3 3" />
        <line x1="8" y1="55" x2="352" y2="55" stroke="rgba(255,255,255,0.06)" strokeDasharray="3 3" />
        <line x1="8" y1="82" x2="352" y2="82" stroke="rgba(255,255,255,0.06)" strokeDasharray="3 3" />

        {secondarySegments?.map((seg, idx) => (
          <polyline
            key={`sec-${idx}`}
            fill="none"
            stroke={secondaryStroke}
            strokeWidth="1.25"
            strokeDasharray="4 3"
            strokeOpacity="0.7"
            points={segmentToPolylinePoints(seg)}
          />
        ))}

        {segments.map((seg, idx) => (
          <polyline
            key={`pri-${idx}`}
            fill="none"
            stroke={stroke}
            strokeWidth="1.75"
            strokeLinejoin="round"
            strokeLinecap="round"
            points={segmentToPolylinePoints(seg)}
          />
        ))}
      </svg>
    </div>
  );
}

export function MetricsTab({ api, jobId }: MetricsTabProps) {
  const [overlay, setOverlay] = useState<MetricsOverlay | null>(null);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState<string | null>(null);

  useEffect(() => {
    let cancelled = false;
    setLoading(true);
    setError(null);
    api
      .getSandboxMetrics(jobId)
      .then((res) => {
        if (!cancelled) {
          setOverlay(res);
          setLoading(false);
        }
      })
      .catch((err) => {
        if (!cancelled) {
          setError(err instanceof Error ? err.message : 'Failed to load metrics');
          setLoading(false);
        }
      });
    return () => {
      cancelled = true;
    };
  }, [api, jobId]);

  const series = useMemo(() => {
    if (!overlay || overlay.response.status !== 'points') return [];
    return deriveMetricsSeries(overlay.response, {
      gpuUtilByTs: overlay.gpuUtilByTs,
      netMbpsByTs: overlay.netMbpsByTs,
    });
  }, [overlay]);

  if (loading) {
    return <div className="empty-state">Loading sandbox metrics…</div>;
  }

  if (error) {
    return <div className="notice-bar error">{error}</div>;
  }

  if (!overlay) {
    return <div className="empty-state">No metrics available.</div>;
  }

  const { response } = overlay;
  if (response.status !== 'points') {
    const empty = METRICS_EMPTY_MESSAGES[response.status];
    return (
      <div className="empty-state" data-testid="metrics-empty-state">
        <div className="mono" style={{ fontSize: 13, color: 'var(--ink-primary)', marginBottom: 6 }}>
          {empty.title} ({response.status})
        </div>
        <div>{empty.detail}</div>
      </div>
    );
  }

  const latest = series[series.length - 1];
  const cpuMax = Math.max(response.allocated_cpu_millis, 1000);
  const memMax = Math.max(response.allocated_memory_mib, 256);

  const cpuSegs = buildGapSegments(series, (p) => p.cpuMillis, {
    width: 360,
    height: 110,
    maxY: cpuMax,
    intervalMs: response.interval_ms,
  });
  const memSegs = buildGapSegments(series, (p) => p.memoryMib, {
    width: 360,
    height: 110,
    maxY: memMax,
    intervalMs: response.interval_ms,
  });
  const memPeakSegs = buildGapSegments(series, (p) => p.memoryPeakMib, {
    width: 360,
    height: 110,
    maxY: memMax,
    intervalMs: response.interval_ms,
  });
  const gpuSegs = buildGapSegments(series, (p) => p.gpuUtilPct, {
    width: 360,
    height: 110,
    maxY: 100,
    intervalMs: response.interval_ms,
  });
  const netSegs = buildGapSegments(series, (p) => p.netMbps, {
    width: 360,
    height: 110,
    maxY: 120,
    intervalMs: response.interval_ms,
  });

  return (
    <div className="flex-col" style={{ gap: 12 }}>
      <div className="flex-between" style={{ flexWrap: 'wrap', gap: 8 }}>
        <div className="row-actions">
          <span className="badge mono">attempt #{response.attempt}</span>
          <span className="badge mono">interval {response.interval_ms}ms</span>
          <span className="badge mono">{response.points.length} samples</span>
          {response.peaks_sampled && (
            <span className="badge badge-stopped" data-testid="peaks-sampled-badge">
              peaks_sampled
            </span>
          )}
        </div>
        <span className="mono text-muted" style={{ fontSize: 11 }}>
          alloc {response.allocated_cpu_millis}m CPU · {response.allocated_memory_mib} MiB RAM
        </span>
      </div>

      <div className="grid-2">
        <MetricChartCard
          title="CPU Rate"
          unit="m"
          latestText={latest?.cpuMillis !== null && latest?.cpuMillis !== undefined ? `${latest.cpuMillis}m` : '—'}
          stroke="#67E8F9"
          segments={cpuSegs}
          maxYLabel={String(cpuMax)}
        />
        <MetricChartCard
          title="Memory (Current & Peak)"
          unit="MiB"
          latestText={latest ? `${latest.memoryMib} MiB` : '—'}
          stroke="#C4B5FD"
          secondaryStroke="#A78BFA"
          secondaryLabel={latest ? `peak ${latest.memoryPeakMib} MiB` : undefined}
          segments={memSegs}
          secondarySegments={memPeakSegs}
          maxYLabel={String(memMax)}
        />
        <MetricChartCard
          title="GPU Utilization"
          unit="%"
          latestText={latest?.gpuUtilPct !== undefined ? `${latest.gpuUtilPct}%` : 'n/a'}
          stroke="#F472B6"
          segments={gpuSegs}
          maxYLabel="100"
        />
        <MetricChartCard
          title="Network Throughput"
          unit="Mbps"
          latestText={latest?.netMbps !== undefined ? `${latest.netMbps} Mbps` : 'n/a'}
          stroke="#A5F3FC"
          segments={netSegs}
          maxYLabel="120"
        />
      </div>
    </div>
  );
}
