import { Fragment, useEffect, useState } from 'react';
import type { SandboxDetail } from '../types';
import { defaultTimeRange, isValidRfc3339Utc } from '../urlState';
import { SandboxMetricsCharts } from './SandboxMetricsCharts';

const DETAIL_FIELD_ORDER: readonly string[] = [
  'job_id',
  'state',
  'runtime',
  'tier',
  'tenant_id',
  'worker_id',
  'attempt',
  'epoch',
  'control_endpoint',
  'cpu_millis',
  'memory_mib',
  'preemption_outcome',
  'batch_start_deadline_unix_ms',
  'spec_digest',
  'last_snapshot',
  'surface',
];

const TIME_PRESETS: readonly { minutes: number; label: string }[] = [
  { minutes: 15, label: '15m' },
  { minutes: 60, label: '1h' },
  { minutes: 360, label: '6h' },
  { minutes: 1440, label: '24h' },
];

export interface DetailPaneProps {
  selectedId: string | null;
  active?: boolean;
  sandboxAttempt?: number | null;
  t0: string | null;
  t1: string | null;
  detail: SandboxDetail | null;
  detailMessage: string | null;
  onClose: () => void;
  onUpdateTimeRange: (nextT0: string | null, nextT1: string | null) => void;
}

function KeyValueList({ entries }: { entries: readonly [string, unknown][] }) {
  return (
    <dl className="kv-list">
      {entries.map(([key, val]) => (
        <Fragment key={key}>
          <dt className="kv-key">{key}</dt>
          <dd className="kv-val num">
            {key === 'state' && typeof val === 'string' ? (
              <span className="state-badge">
                <span className={`state-dot state-${val}`} aria-hidden="true" />
                <span className={`state-text-${val}`}>{val}</span>
              </span>
            ) : typeof val === 'number' ? (
              String(val)
            ) : typeof val === 'boolean' ? (
              val ? 'true' : 'false'
            ) : val === null || val === undefined ? (
              'null'
            ) : (
              String(val)
            )}
          </dd>
        </Fragment>
      ))}
    </dl>
  );
}

function DetailBody({ data }: { data: SandboxDetail }) {
  const seen = new Set<string>();
  const scalarEntries: [string, unknown][] = [];
  const nestedEntries: [string, unknown][] = [];

  const pushKey = (k: string) => {
    if (seen.has(k) || !Object.prototype.hasOwnProperty.call(data, k)) return;
    seen.add(k);
    const v = data[k];
    if (v !== null && typeof v === 'object') {
      nestedEntries.push([k, v]);
    } else {
      scalarEntries.push([k, v]);
    }
  };

  for (const k of DETAIL_FIELD_ORDER) pushKey(k);
  for (const k of Object.keys(data)) pushKey(k);

  return (
    <>
      <KeyValueList entries={scalarEntries} />
      {nestedEntries.map(([k, obj]) => (
        <Fragment key={k}>
          <div className="detail-subhead">{k}</div>
          {Array.isArray(obj) ? (
            <div className="detail-notice num">{JSON.stringify(obj)}</div>
          ) : (
            <KeyValueList
              entries={Object.entries(obj as Record<string, unknown>).map(([sk, sv]) => [
                sk,
                sv !== null && typeof sv === 'object' ? JSON.stringify(sv) : sv,
              ])}
            />
          )}
        </Fragment>
      ))}
    </>
  );
}

export function DetailPane({
  selectedId,
  active,
  sandboxAttempt = null,
  t0,
  t1,
  detail,
  detailMessage,
  onClose,
  onUpdateTimeRange,
}: DetailPaneProps) {
  const [draftT0, setDraftT0] = useState(t0 || '');
  const [draftT1, setDraftT1] = useState(t1 || '');
  const [copyLabel, setCopyLabel] = useState('Copy link');

  const isMetricsActive = (active ?? Boolean(selectedId)) && selectedId !== null;
  const detailAttempt =
    detail !== null &&
    selectedId !== null &&
    detail.job_id === selectedId &&
    typeof detail.attempt === 'number' &&
    Number.isSafeInteger(detail.attempt) &&
    detail.attempt >= 0
      ? detail.attempt
      : null;
  const effectiveAttempt = detailAttempt ?? sandboxAttempt;

  useEffect(() => {
    setDraftT0(t0 || '');
  }, [t0]);

  useEffect(() => {
    setDraftT1(t1 || '');
  }, [t1]);

  const commitTimeRange = () => {
    const trimmed0 = draftT0.trim();
    const trimmed1 = draftT1.trim();
    let next0 = t0;
    let next1 = t1;
    let changed = false;

    if (isValidRfc3339Utc(trimmed0)) {
      if (t0 !== trimmed0) {
        next0 = trimmed0;
        changed = true;
      }
    } else {
      setDraftT0(t0 || '');
    }

    if (isValidRfc3339Utc(trimmed1)) {
      if (t1 !== trimmed1) {
        next1 = trimmed1;
        changed = true;
      }
    } else {
      setDraftT1(t1 || '');
    }

    if (changed) {
      onUpdateTimeRange(next0, next1);
    }
  };

  const handleCopyLink = async () => {
    const url = window.location.href;
    try {
      if (navigator.clipboard && navigator.clipboard.writeText) {
        await navigator.clipboard.writeText(url);
      } else {
        const ta = document.createElement('textarea');
        ta.value = url;
        ta.style.position = 'fixed';
        ta.style.opacity = '0';
        document.body.appendChild(ta);
        ta.select();
        document.execCommand('copy');
        ta.remove();
      }
      setCopyLabel('Copied');
      setTimeout(() => setCopyLabel('Copy link'), 1200);
    } catch {
      setCopyLabel('Copy failed');
      setTimeout(() => setCopyLabel('Copy link'), 1500);
    }
  };

  return (
    <aside
      id="detail-pane"
      className="detail-pane"
      aria-label="Sandbox detail"
      hidden={!selectedId}
    >
      <div className="detail-header">
        <div className="detail-title-wrap">
          <span className="detail-kicker">Sandbox</span>
          <h2 id="detail-title" className="detail-title num">
            {selectedId || '—'}
          </h2>
        </div>
        <div className="detail-actions">
          <button type="button" id="detail-copy" className="ctrl-btn" onClick={handleCopyLink}>
            {copyLabel}
          </button>
          <button
            type="button"
            id="detail-close"
            className="ctrl-btn"
            aria-label="Close detail pane"
            onClick={onClose}
          >
            ×
          </button>
        </div>
      </div>

      <div className="detail-timerange">
        <div className="detail-section-head">
          <span className="detail-section-title">Time range (UTC)</span>
          <span className="detail-section-note">Queries metrics window</span>
        </div>
        <div className="timerange-grid">
          <label className="timerange-field" htmlFor="range-t0">
            <span className="ctrl-label">t0</span>
            <input
              id="range-t0"
              type="text"
              className="timerange-input num"
              spellCheck={false}
              autoComplete="off"
              value={draftT0}
              onChange={(e) => setDraftT0(e.target.value)}
              onBlur={commitTimeRange}
              onKeyDown={(e) => {
                if (e.key === 'Enter') commitTimeRange();
              }}
            />
          </label>
          <label className="timerange-field" htmlFor="range-t1">
            <span className="ctrl-label">t1</span>
            <input
              id="range-t1"
              type="text"
              className="timerange-input num"
              spellCheck={false}
              autoComplete="off"
              value={draftT1}
              onChange={(e) => setDraftT1(e.target.value)}
              onBlur={commitTimeRange}
              onKeyDown={(e) => {
                if (e.key === 'Enter') commitTimeRange();
              }}
            />
          </label>
        </div>
        <div className="timerange-presets" role="group" aria-label="Time range presets">
          {TIME_PRESETS.map((p) => (
            <button
              key={p.minutes}
              type="button"
              className="preset-btn"
              data-minutes={p.minutes}
              onClick={() => {
                const range = defaultTimeRange(p.minutes);
                setDraftT0(range.t0);
                setDraftT1(range.t1);
                onUpdateTimeRange(range.t0, range.t1);
              }}
            >
              {p.label}
            </button>
          ))}
        </div>
      </div>

      <div id="detail-body" className="detail-body">
        <SandboxMetricsCharts
          jobId={isMetricsActive ? selectedId : null}
          t0={t0}
          t1={t1}
          attempt={effectiveAttempt}
        />
        {detailMessage ? (
          <div className="detail-notice">{detailMessage}</div>
        ) : detail ? (
          <DetailBody data={detail} />
        ) : null}
      </div>
    </aside>
  );
}
