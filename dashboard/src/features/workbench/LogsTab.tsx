import { useEffect, useMemo, useRef, useState } from 'react';
import { useVirtualizer } from '@tanstack/react-virtual';
import type { SandboxLogEntry } from '@rvisor/sdk';
import type { DashboardApi } from '../../api/types';
import { compileLogFilter, matchesLogFilter, parseAnsi } from '../../utils/ansi';
import { formatTimeShort } from '../../utils/format';

interface LogsTabProps {
  api: DashboardApi;
  jobId: string;
}

export function LogsTab({ api, jobId }: LogsTabProps) {
  const [entries, setEntries] = useState<SandboxLogEntry[]>([]);
  const [pattern, setPattern] = useState('');
  const [streamFilter, setStreamFilter] = useState<'all' | 'stdout' | 'stderr'>('all');
  const [autoFollow, setAutoFollow] = useState(true);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState<string | null>(null);
  const parentRef = useRef<HTMLDivElement | null>(null);

  useEffect(() => {
    let cancelled = false;
    setLoading(true);
    setError(null);
    api
      .getSandboxLogs(jobId, 500)
      .then((res) => {
        if (!cancelled) {
          setEntries(res.entries);
          setLoading(false);
        }
      })
      .catch((err) => {
        if (!cancelled) {
          setError(err instanceof Error ? err.message : 'Failed to load logs');
          setLoading(false);
        }
      });
    return () => {
      cancelled = true;
    };
  }, [api, jobId]);

  const compiled = useMemo(() => compileLogFilter(pattern), [pattern]);

  const filtered = useMemo(() => {
    return entries.filter((entry) => {
      if (streamFilter !== 'all' && entry.stream !== streamFilter) return false;
      return matchesLogFilter(entry.line, compiled.regex);
    });
  }, [entries, streamFilter, compiled.regex]);

  const virtualizer = useVirtualizer({
    count: filtered.length,
    getScrollElement: () => parentRef.current,
    estimateSize: () => 24,
    overscan: 12,
  });

  useEffect(() => {
    if (autoFollow && filtered.length > 0) {
      virtualizer.scrollToIndex(filtered.length - 1, { align: 'end' });
    }
  }, [autoFollow, filtered.length, virtualizer]);

  const virtualItems = virtualizer.getVirtualItems();
  const rowsToRender =
    virtualItems.length > 0
      ? virtualItems.map((vi) => ({ index: vi.index, top: vi.start, entry: filtered[vi.index] }))
      : filtered.slice(0, 100).map((entry, index) => ({ index, top: index * 24, entry }));

  return (
    <div className="flex-col" style={{ gap: 10 }}>
      <div className="flex-between" style={{ flexWrap: 'wrap', gap: 8 }}>
        <div className="flex-row" style={{ flex: 1, minWidth: 240 }}>
          <input
            className="input mono"
            style={{ flex: 1 }}
            value={pattern}
            onChange={(e) => setPattern(e.target.value)}
            placeholder="Filter logs by regex (e.g. WARN|ERR|ttft)…"
            aria-label="Log regex filter"
          />
          <select
            className="select"
            value={streamFilter}
            onChange={(e) => setStreamFilter(e.target.value as 'all' | 'stdout' | 'stderr')}
            aria-label="Log stream filter"
          >
            <option value="all">all streams</option>
            <option value="stdout">stdout</option>
            <option value="stderr">stderr</option>
          </select>
        </div>
        <div className="row-actions">
          <label className="flex-row" style={{ fontSize: 12, color: 'var(--ink-secondary)', cursor: 'pointer' }}>
            <input
              type="checkbox"
              checked={autoFollow}
              onChange={(e) => setAutoFollow(e.target.checked)}
            />
            <span>Auto-follow</span>
          </label>
          <span className="badge mono">{filtered.length} / {entries.length} lines</span>
        </div>
      </div>

      {compiled.error && (
        <div className="notice-bar error" role="alert">
          Invalid regex: {compiled.error}
        </div>
      )}

      {error && <div className="notice-bar error">{error}</div>}

      <div ref={parentRef} className="log-viewport" data-testid="log-viewport">
        {loading ? (
          <div className="empty-state" style={{ border: 'none' }}>Loading logs…</div>
        ) : filtered.length === 0 ? (
          <div className="empty-state" style={{ border: 'none' }}>No log lines match the current filter.</div>
        ) : (
          <div style={{ height: Math.max(virtualizer.getTotalSize(), rowsToRender.length * 24), position: 'relative' }}>
            {rowsToRender.map(({ index, top, entry }) => {
              const spans = parseAnsi(entry.line);
              return (
                <div
                  key={`${entry.timestamp_unix_ms}-${index}`}
                  className="log-line"
                  style={{ position: 'absolute', top, left: 0, right: 0 }}
                >
                  <span className="text-muted">{formatTimeShort(entry.timestamp_unix_ms)}</span>
                  <span style={{ color: entry.stream === 'stderr' ? 'var(--opal-error)' : 'var(--opal-cyan)' }}>
                    {entry.stream}
                  </span>
                  <span>
                    {spans.map((span, sIdx) => (
                      <span
                        key={sIdx}
                        style={{
                          color: span.color,
                          backgroundColor: span.bgColor,
                          fontWeight: span.bold ? 600 : undefined,
                          opacity: span.dim ? 0.65 : undefined,
                          fontStyle: span.italic ? 'italic' : undefined,
                          textDecoration: span.underline ? 'underline' : undefined,
                        }}
                      >
                        {span.text}
                      </span>
                    ))}
                  </span>
                </div>
              );
            })}
          </div>
        )}
      </div>
    </div>
  );
}
