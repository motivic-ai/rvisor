import {
  useCallback,
  useDeferredValue,
  useEffect,
  useRef,
  useState,
  useSyncExternalStore,
} from 'react';
import { DetailPane } from './components/DetailPane';
import { QuotasView } from './components/QuotasView';
import { SandboxGrid } from './components/SandboxGrid';
import { StatusBar, StatusStore } from './components/StatusBar';
import { SummaryStrip } from './components/SummaryStrip';
import { TopBar } from './components/TopBar';
import { WorkersView } from './components/WorkersView';
import { fmtNum, fmtUtcClock } from './format';
import {
  bindViewAccessors,
  dashInstrumentation,
  epochNow,
  recordPoll,
  schedulePaintStamp,
} from './metrics';
import { SandboxStore } from './store';
import type {
  DashboardUrlState,
  QuotasResponse,
  RawSandbox,
  SandboxDetail,
  SandboxSummary,
  SandboxesResponse,
  SortSpec,
  ViewName,
  WorkersResponse,
} from './types';
import {
  ALL_STATES,
  defaultTimeRange,
  readStateFromUrl,
  writeStateToUrl,
} from './urlState';

const textDecoder = new TextDecoder();

interface FetchBytesResult {
  ok: boolean;
  aborted: boolean;
  status: number;
  bytes: number;
  sent: number;
  received: number;
  buf: ArrayBuffer | null;
}

function isAbortError(err: unknown): boolean {
  return typeof err === 'object' && err !== null && (err as { name?: string }).name === 'AbortError';
}

function parseJsonObject(buf: ArrayBuffer): Record<string, unknown> | null {
  try {
    const parsed: unknown = JSON.parse(textDecoder.decode(buf));
    if (parsed === null || typeof parsed !== 'object' || Array.isArray(parsed)) {
      return null;
    }
    return parsed as Record<string, unknown>;
  } catch {
    return null;
  }
}

const MAX_SANDBOX_PAGES = 500;

function deriveSandboxSummary(sandboxes: readonly RawSandbox[]): SandboxSummary {
  let pending = 0;
  let placed = 0;
  let running = 0;
  let exited = 0;
  for (const sb of sandboxes) {
    if (sb.state === 'pending') pending += 1;
    else if (sb.state === 'placed') placed += 1;
    else if (sb.state === 'running') running += 1;
    else exited += 1;
  }
  return {
    total: sandboxes.length,
    pending,
    placed,
    running,
    exited,
    shard_count: 1,
  };
}

function deriveWorkersSummary(workers: readonly WorkersResponse['workers'][number][]) {
  let ready = 0;
  let draining = 0;
  let reclaimable = 0;
  for (const w of workers) {
    if (w.draining || w.state === 'draining') draining += 1;
    else ready += 1;
    if (w.reclaimable) reclaimable += 1;
  }
  return { total: workers.length, ready, draining, reclaimable };
}

async function fetchJsonWithBytes(url: string, signal: AbortSignal): Promise<FetchBytesResult> {
  const sent = epochNow();
  try {
    const resp = await fetch(url, {
      headers: { Accept: 'application/json' },
      cache: 'no-store',
      signal,
    });
    const buf = await resp.arrayBuffer();
    const received = epochNow();
    return {
      ok: resp.ok,
      aborted: false,
      status: resp.status,
      bytes: buf.byteLength,
      sent,
      received,
      buf,
    };
  } catch (err) {
    return {
      ok: false,
      aborted: signal.aborted || isAbortError(err),
      status: 0,
      bytes: 0,
      sent,
      received: epochNow(),
      buf: null,
    };
  }
}

export interface AppProps {
  store?: SandboxStore;
  autoPoll?: boolean;
}

export function App({ store: externalStore, autoPoll = true }: AppProps) {
  const [urlState, setUrlState] = useState<DashboardUrlState>(() => readStateFromUrl());
  const [filterInput, setFilterInput] = useState<string>(() => urlState.q);
  const deferredQuery = useDeferredValue(filterInput);

  const [store] = useState<SandboxStore>(
    () =>
      externalStore ??
      new SandboxStore({
        q: urlState.q,
        states: urlState.states,
        sort: urlState.sort,
      }),
  );
  const [statusStore] = useState<StatusStore>(() => new StatusStore());

  const snapshot = useSyncExternalStore(store.subscribe, store.getSnapshot);

  const [pollIntervalMs, setPollIntervalMs] = useState<number>(2000);
  const [paused, setPaused] = useState<boolean>(false);
  const [workersData, setWorkersData] = useState<WorkersResponse | null>(null);
  const [workersForbidden, setWorkersForbidden] = useState<boolean>(false);
  const [quotasData, setQuotasData] = useState<QuotasResponse | null>(null);
  const [detail, setDetail] = useState<SandboxDetail | null>(null);
  const [detailMessage, setDetailMessage] = useState<string | null>(null);
  const [scrollToSelectedSeq, setScrollToSelectedSeq] = useState<number>(() =>
    urlState.id ? 1 : 0,
  );

  // Refs for polling loop and async cancellation without re-subscribing effects.
  const urlStateRef = useRef<DashboardUrlState>(urlState);
  urlStateRef.current = { ...urlState, q: filterInput };

  const pollIntervalRef = useRef<number>(pollIntervalMs);
  pollIntervalRef.current = pollIntervalMs;

  const pausedRef = useRef<boolean>(paused);
  pausedRef.current = paused;

  const pollTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null);
  const pollGenRef = useRef<number>(0);
  const pollAbortRef = useRef<AbortController | null>(null);
  const lastGoodReadMsRef = useRef<Record<ViewName, number>>({
    sandboxes: 0,
    workers: 0,
    quotas: 0,
  });
  const detailFetchSeqRef = useRef<number>(0);
  const detailAbortRef = useRef<AbortController | null>(null);
  const lastDetailIdRef = useRef<string | null>(null);
  const unmountedRef = useRef<boolean>(false);

  const cancelActivePoll = useCallback(() => {
    pollGenRef.current += 1;
    if (pollTimerRef.current !== null) {
      clearTimeout(pollTimerRef.current);
      pollTimerRef.current = null;
    }
    if (pollAbortRef.current !== null) {
      pollAbortRef.current.abort();
      pollAbortRef.current = null;
    }
  }, []);

  // Bind store total accessor to window.__dash.
  useEffect(() => {
    bindViewAccessors({ total: () => store.size() });
    return () => {
      if (!externalStore) {
        store.dispose();
      }
    };
  }, [store, externalStore]);

  // Propagate deferred filter query, state toggles, and sort to the chunked store filter.
  useEffect(() => {
    store.setFilter({
      q: deferredQuery,
      states: urlState.states,
      sort: urlState.sort,
    });
  }, [store, deferredQuery, urlState.states, urlState.sort]);

  const fetchSandboxDetail = useCallback(async (jobId: string) => {
    const seq = ++detailFetchSeqRef.current;
    detailAbortRef.current?.abort();
    const controller = new AbortController();
    detailAbortRef.current = controller;

    if (lastDetailIdRef.current !== jobId) {
      lastDetailIdRef.current = jobId;
      setDetail(null);
      setDetailMessage('Loading sandbox detail…');
    }

    const isStale = () =>
      unmountedRef.current ||
      controller.signal.aborted ||
      seq !== detailFetchSeqRef.current ||
      urlStateRef.current.id !== jobId;

    try {
      const resp = await fetch(`/v1/sandboxes/${encodeURIComponent(jobId)}`, {
        headers: { Accept: 'application/json' },
        cache: 'no-store',
        signal: controller.signal,
      });
      if (isStale()) return;
      const text = await resp.text();
      if (isStale()) return;

      if (!resp.ok) {
        let msg = `HTTP ${resp.status}`;
        try {
          const err = JSON.parse(text) as { message?: string };
          if (err && err.message) msg = `HTTP ${resp.status}: ${err.message}`;
        } catch {
          // Use HTTP status fallback.
        }
        setDetail(null);
        setDetailMessage(msg);
        return;
      }

      let parsed: unknown;
      try {
        parsed = JSON.parse(text);
      } catch {
        setDetail(null);
        setDetailMessage('Invalid JSON in sandbox detail response.');
        return;
      }
      if (parsed === null || typeof parsed !== 'object' || Array.isArray(parsed)) {
        setDetail(null);
        setDetailMessage('Invalid JSON object in sandbox detail response.');
        return;
      }
      setDetailMessage(null);
      setDetail(parsed as SandboxDetail);
    } catch (err) {
      if (isStale() || isAbortError(err)) {
        return;
      }
      setDetail(null);
      setDetailMessage('Failed to load sandbox detail.');
    } finally {
      if (detailAbortRef.current === controller) {
        detailAbortRef.current = null;
      }
    }
  }, []);

  const scheduleNextPoll = useCallback(() => {
    if (pollTimerRef.current !== null) {
      clearTimeout(pollTimerRef.current);
      pollTimerRef.current = null;
    }
    if (pausedRef.current || unmountedRef.current || !autoPoll) return;
    pollTimerRef.current = setTimeout(() => {
      pollTimerRef.current = null;
      void pollOnceRef.current();
    }, pollIntervalRef.current);
  }, [autoPoll]);

  const pollOnceRef = useRef<() => Promise<void>>(async () => {});

  const pollOnce = useCallback(async () => {
    if (unmountedRef.current) return;
    cancelActivePoll();
    const myGen = pollGenRef.current;
    const controller = new AbortController();
    pollAbortRef.current = controller;
    const isCurrent = () =>
      !unmountedRef.current && myGen === pollGenRef.current && !controller.signal.aborted;
    const view = urlStateRef.current.view;

    const recordErrorPoll = (res: FetchBytesResult, detailText?: string) => {
      const applied = epochNow();
      const rec = recordPoll({
        sent: res.sent,
        received: res.received,
        applied,
        bytes: res.bytes,
        status: res.status,
      });
      schedulePaintStamp(null, rec);
      statusStore.setError(res.status, lastGoodReadMsRef.current[view], detailText);
    };

    try {
      if (view === 'sandboxes') {
        let singlePageSandboxes: RawSandbox[] | null = null;
        let combinedSandboxes: RawSandbox[] | null = null;
        let summary: SandboxSummary | undefined;
        let totalBytes = 0;
        let firstSent = epochNow();
        let lastReceived = firstSent;
        let lastStatus = 200;
        let nextCursor: string | null = null;
        const seenCursors = new Set<string>();

        for (let page = 0; page < MAX_SANDBOX_PAGES; page++) {
          const url = nextCursor
            ? `/v1/sandboxes?cursor=${encodeURIComponent(nextCursor)}`
            : '/v1/sandboxes';
          const res = await fetchJsonWithBytes(url, controller.signal);
          if (!isCurrent() || res.aborted) return;
          if (page === 0) firstSent = res.sent;
          lastReceived = res.received;
          lastStatus = res.status;
          totalBytes += res.bytes;

          if (!res.ok || !res.buf) {
            recordErrorPoll({
              ...res,
              sent: firstSent,
              received: lastReceived,
              bytes: totalBytes,
            });
            return;
          }

          const parsedObj = parseJsonObject(res.buf);
          if (!parsedObj || !Array.isArray(parsedObj.sandboxes)) {
            recordErrorPoll(
              { ...res, sent: firstSent, received: lastReceived, bytes: totalBytes },
              'invalid JSON',
            );
            return;
          }
          const data = parsedObj as unknown as SandboxesResponse;
          if (page === 0) {
            singlePageSandboxes = data.sandboxes;
          } else {
            if (combinedSandboxes === null) {
              combinedSandboxes = singlePageSandboxes ? singlePageSandboxes.slice() : [];
            }
            for (let i = 0; i < data.sandboxes.length; i++) {
              combinedSandboxes.push(data.sandboxes[i]);
            }
          }
          if (data.summary) {
            summary = data.summary;
          }
          const rawNext = typeof data.next_cursor === 'string' && data.next_cursor.length > 0
            ? data.next_cursor
            : null;
          if (!rawNext || seenCursors.has(rawNext)) {
            break;
          }
          seenCursors.add(rawNext);
          nextCursor = rawNext;
        }

        const allSandboxes = combinedSandboxes ?? singlePageSandboxes ?? [];
        const effectiveSummary = summary ?? deriveSandboxSummary(allSandboxes);
        const { addedIds } = store.applySnapshot(allSandboxes, effectiveSummary);
        const applied = epochNow();
        const readMs = Date.now();
        lastGoodReadMsRef.current.sandboxes = readMs;

        const rec = recordPoll({
          sent: firstSent,
          received: lastReceived,
          applied,
          bytes: totalBytes,
          status: lastStatus,
        });
        schedulePaintStamp(addedIds, rec);

        const totalCount = store.size();
        const updateStatus = () => {
          if (!isCurrent() || urlStateRef.current.view !== 'sandboxes') return;
          if (pausedRef.current) {
            statusStore.setPaused(readMs);
          } else {
            statusStore.setOk(
              `Live · last read ${fmtUtcClock(readMs)}`,
              `${fmtNum(totalCount)} sandboxes · ${fmtNum(dashInstrumentation.rows())} DOM rows`,
            );
          }
        };
        updateStatus();
        if (typeof requestAnimationFrame === 'function') {
          requestAnimationFrame(updateStatus);
        }

        const activeId = urlStateRef.current.id;
        if (activeId) {
          void fetchSandboxDetail(activeId);
        }
      } else if (view === 'workers') {
        const res = await fetchJsonWithBytes('/internal/v1/workers', controller.signal);
        if (!isCurrent() || res.aborted) return;
        if (res.status === 403 || res.status === 404) {
          setWorkersForbidden(true);
          setWorkersData(null);
          const applied = epochNow();
          const rec = recordPoll({
            sent: res.sent,
            received: res.received,
            applied,
            bytes: res.bytes,
            status: res.status,
          });
          schedulePaintStamp(null, rec);
          statusStore.setOk(
            res.status === 404
              ? 'Workers: unavailable (404) — internal listener only'
              : 'Workers: not permitted (403) — tenant key scope',
            '',
          );
          return;
        }
        if (!res.ok || !res.buf) {
          recordErrorPoll(res);
          return;
        }

        const parsedObj = parseJsonObject(res.buf);
        if (!parsedObj || !Array.isArray(parsedObj.workers)) {
          recordErrorPoll(res, 'invalid JSON');
          return;
        }
        const parsed = parsedObj as unknown as WorkersResponse;
        const normalizedWorkers: WorkersResponse = parsed.summary
          ? parsed
          : { ...parsed, summary: deriveWorkersSummary(parsed.workers) };
        setWorkersForbidden(false);
        setWorkersData(normalizedWorkers);
        const readMs = Date.now();
        lastGoodReadMsRef.current.workers = readMs;
        const applied = epochNow();
        const rec = recordPoll({
          sent: res.sent,
          received: res.received,
          applied,
          bytes: res.bytes,
          status: res.status,
        });
        schedulePaintStamp(null, rec);
        if (pausedRef.current) {
          statusStore.setPaused(readMs);
        } else {
          statusStore.setOk(
            `Live · last read ${fmtUtcClock(readMs)}`,
            `${fmtNum(parsed.workers.length)} workers`,
          );
        }
      } else if (view === 'quotas') {
        const res = await fetchJsonWithBytes('/v1/quotas', controller.signal);
        if (!isCurrent() || res.aborted) return;
        if (!res.ok || !res.buf) {
          recordErrorPoll(res);
          return;
        }

        const parsedObj = parseJsonObject(res.buf);
        let parsed: QuotasResponse;
        if (parsedObj && Array.isArray(parsedObj.quotas)) {
          parsed = parsedObj as unknown as QuotasResponse;
        } else if (parsedObj && typeof parsedObj.workspace_id === 'string') {
          parsed = { quotas: [parsedObj as unknown as QuotasResponse['quotas'][number]] };
        } else {
          recordErrorPoll(res, 'invalid JSON');
          return;
        }
        setQuotasData(parsed);
        const readMs = Date.now();
        lastGoodReadMsRef.current.quotas = readMs;
        const applied = epochNow();
        const rec = recordPoll({
          sent: res.sent,
          received: res.received,
          applied,
          bytes: res.bytes,
          status: res.status,
        });
        schedulePaintStamp(null, rec);
        if (pausedRef.current) {
          statusStore.setPaused(readMs);
        } else {
          statusStore.setOk(
            `Live · last read ${fmtUtcClock(readMs)}`,
            `${fmtNum(parsed.quotas.length)} tenants`,
          );
        }
      }
    } finally {
      if (pollAbortRef.current === controller) {
        pollAbortRef.current = null;
      }
      if (isCurrent()) {
        scheduleNextPoll();
      }
    }
  }, [cancelActivePoll, store, statusStore, fetchSandboxDetail, scheduleNextPoll]);

  pollOnceRef.current = pollOnce;

  // Boot poll + initial detail fetch + cleanup on unmount.
  useEffect(() => {
    unmountedRef.current = false;
    if (autoPoll) {
      if (urlStateRef.current.view === 'sandboxes' && urlStateRef.current.id) {
        void fetchSandboxDetail(urlStateRef.current.id);
      }
      void pollOnce();
    }
    return () => {
      unmountedRef.current = true;
      cancelActivePoll();
      detailAbortRef.current?.abort();
      detailAbortRef.current = null;
    };
  }, [autoPoll, cancelActivePoll, fetchSandboxDetail, pollOnce]);

  // Browser back/forward navigation via popstate.
  useEffect(() => {
    const onPopState = () => {
      const prevView = urlStateRef.current.view;
      const prevId = urlStateRef.current.id;
      const next = readStateFromUrl();
      urlStateRef.current = next;
      setUrlState(next);
      setFilterInput(next.q);

      if (next.view === 'sandboxes') {
        if (next.id) {
          setScrollToSelectedSeq((s) => s + 1);
          if (next.id !== prevId) {
            void fetchSandboxDetail(next.id);
          }
        } else {
          lastDetailIdRef.current = null;
          detailAbortRef.current?.abort();
          detailAbortRef.current = null;
        }
      }
      if (next.view !== prevView) {
        cancelActivePoll();
        if (autoPoll && !pausedRef.current) {
          void pollOnce();
        }
      }
    };

    window.addEventListener('popstate', onPopState);
    return () => window.removeEventListener('popstate', onPopState);
  }, [autoPoll, cancelActivePoll, fetchSandboxDetail, pollOnce]);

  const commitUrlState = useCallback(
    (next: DashboardUrlState, options: { replace?: boolean } = {}) => {
      urlStateRef.current = next;
      setUrlState(next);
      writeStateToUrl(next, options);
    },
    [],
  );

  const handleSelectView = useCallback(
    (nextView: ViewName) => {
      if (urlStateRef.current.view === nextView) return;
      const next: DashboardUrlState = { ...urlStateRef.current, view: nextView };
      commitUrlState(next, { replace: false });
      cancelActivePoll();
      if (autoPoll && !pausedRef.current) {
        void pollOnce();
      }
    },
    [autoPoll, cancelActivePoll, commitUrlState, pollOnce],
  );

  const handleChangePollInterval = useCallback(
    (ms: number) => {
      pollIntervalRef.current = ms;
      setPollIntervalMs(ms);
      scheduleNextPoll();
    },
    [scheduleNextPoll],
  );

  const handleTogglePause = useCallback(() => {
    const nextPaused = !pausedRef.current;
    pausedRef.current = nextPaused;
    setPaused(nextPaused);
    if (nextPaused) {
      cancelActivePoll();
      statusStore.setPaused(lastGoodReadMsRef.current[urlStateRef.current.view]);
    } else if (autoPoll) {
      void pollOnce();
    }
  }, [autoPoll, cancelActivePoll, pollOnce, statusStore]);

  const handleRefresh = useCallback(() => {
    void pollOnce();
  }, [pollOnce]);

  const handleFilterChange = useCallback(
    (nextQ: string) => {
      setFilterInput(nextQ);
      const next: DashboardUrlState = { ...urlStateRef.current, q: nextQ };
      urlStateRef.current = next;
      writeStateToUrl(next, { replace: true });
    },
    [],
  );

  const handleToggleState = useCallback(
    (st: string) => {
      const nextStates = new Set(urlStateRef.current.states);
      if (nextStates.has(st)) {
        nextStates.delete(st);
      } else {
        nextStates.add(st);
      }
      const next: DashboardUrlState = { ...urlStateRef.current, states: nextStates };
      commitUrlState(next, { replace: false });
    },
    [commitUrlState],
  );

  const handleToggleSort = useCallback(
    (col: 'id' | 'state') => {
      const [curCol, curDir] = urlStateRef.current.sort.split(':');
      const nextDir = curCol === col && curDir === 'asc' ? 'desc' : 'asc';
      const nextSort = `${col}:${nextDir}` as SortSpec;
      const next: DashboardUrlState = { ...urlStateRef.current, sort: nextSort };
      commitUrlState(next, { replace: false });
    },
    [commitUrlState],
  );

  const handleSelectSandbox = useCallback(
    (jobId: string) => {
      const cur = urlStateRef.current;
      let nextT0 = cur.t0;
      let nextT1 = cur.t1;
      if (!nextT0 || !nextT1) {
        const def = defaultTimeRange(60);
        nextT0 = nextT0 || def.t0;
        nextT1 = nextT1 || def.t1;
      }
      const next: DashboardUrlState = { ...cur, id: jobId, t0: nextT0, t1: nextT1 };
      commitUrlState(next, { replace: false });
      void fetchSandboxDetail(jobId);
    },
    [commitUrlState, fetchSandboxDetail],
  );

  const handleCloseDetail = useCallback(() => {
    lastDetailIdRef.current = null;
    detailAbortRef.current?.abort();
    detailAbortRef.current = null;
    const next: DashboardUrlState = { ...urlStateRef.current, id: null };
    commitUrlState(next, { replace: false });
  }, [commitUrlState]);

  const handleUpdateTimeRange = useCallback(
    (nextT0: string | null, nextT1: string | null) => {
      const next: DashboardUrlState = { ...urlStateRef.current, t0: nextT0, t1: nextT1 };
      commitUrlState(next, { replace: false });
    },
    [commitUrlState],
  );

  const filterPending = snapshot.isFiltering || filterInput !== deferredQuery;

  return (
    <div id="app" className="app">
      <TopBar
        view={urlState.view}
        pollIntervalMs={pollIntervalMs}
        paused={paused}
        onSelectView={handleSelectView}
        onChangePollInterval={handleChangePollInterval}
        onTogglePause={handleTogglePause}
        onRefresh={handleRefresh}
      />

      <SummaryStrip
        view={urlState.view}
        sandboxSummary={snapshot.summary}
        workersData={workersData}
        workersForbidden={workersForbidden}
        quotasData={quotasData}
      />

      <main className="workspace">
        <section
          id="view-sandboxes"
          className="view view-sandboxes"
          aria-label="Sandboxes inventory"
          hidden={urlState.view !== 'sandboxes'}
        >
          <div className="toolbar">
            <div className="toolbar-left">
              <label className="filter-wrap" htmlFor="filter-input">
                <span className="ctrl-label">Filter</span>
                <input
                  id="filter-input"
                  type="search"
                  className="filter-input"
                  placeholder="id or state (e.g. 1a, running)"
                  autoComplete="off"
                  spellCheck={false}
                  value={filterInput}
                  onChange={(e) => handleFilterChange(e.target.value)}
                />
              </label>
              <div id="state-toggles" className="state-toggles" role="group" aria-label="Filter by state">
                {ALL_STATES.map((st) => {
                  const active = urlState.states.has(st);
                  return (
                    <button
                      key={st}
                      type="button"
                      className={`state-toggle${active ? ' is-active' : ''}`}
                      data-state={st}
                      aria-pressed={active ? 'true' : 'false'}
                      onClick={() => handleToggleState(st)}
                    >
                      <span className={`state-dot state-${st}`} aria-hidden="true" />
                      {st}
                    </button>
                  );
                })}
              </div>
            </div>
            <div className="toolbar-right">
              <span id="filter-meta" className="meta-text num">
                {`${fmtNum(snapshot.visibleItems.length)} / ${fmtNum(snapshot.total)} shown${
                  filterPending ? ' · updating…' : ''
                }`}
              </span>
            </div>
          </div>

          <div className="split-body">
            <SandboxGrid
              items={snapshot.visibleItems}
              flashingIds={snapshot.flashingIds}
              selectedId={urlState.id}
              sort={urlState.sort}
              scrollToSelectedSeq={scrollToSelectedSeq}
              onSelect={handleSelectSandbox}
              onToggleSort={handleToggleSort}
            />

            <DetailPane
              selectedId={urlState.id}
              t0={urlState.t0}
              t1={urlState.t1}
              detail={detail}
              detailMessage={detailMessage}
              onClose={handleCloseDetail}
              onUpdateTimeRange={handleUpdateTimeRange}
            />
          </div>
        </section>

        <WorkersView
          visible={urlState.view === 'workers'}
          data={workersData}
          forbidden={workersForbidden}
        />

        <QuotasView visible={urlState.view === 'quotas'} data={quotasData} />
      </main>

      <StatusBar store={statusStore} />
    </div>
  );
}
