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
  SandboxDetail,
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
  status: number;
  bytes: number;
  sent: number;
  received: number;
  buf: ArrayBuffer | null;
}

async function fetchJsonWithBytes(url: string): Promise<FetchBytesResult> {
  const sent = epochNow();
  try {
    const resp = await fetch(url, {
      headers: { Accept: 'application/json' },
      cache: 'no-store',
    });
    const buf = await resp.arrayBuffer();
    const received = epochNow();
    return { ok: resp.ok, status: resp.status, bytes: buf.byteLength, sent, received, buf };
  } catch {
    return { ok: false, status: 0, bytes: 0, sent, received: epochNow(), buf: null };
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
  const pollInFlightRef = useRef<boolean>(false);
  const pollQueuedRef = useRef<boolean>(false);
  const lastGoodReadMsRef = useRef<number>(0);
  const detailFetchSeqRef = useRef<number>(0);
  const lastDetailIdRef = useRef<string | null>(null);
  const unmountedRef = useRef<boolean>(false);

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
    if (lastDetailIdRef.current !== jobId) {
      lastDetailIdRef.current = jobId;
      setDetail(null);
      setDetailMessage('Loading sandbox detail…');
    }

    // Literal `<shard>:<sequence>` path segment; guard against path separators.
    if (jobId.includes('/') || jobId.includes('..')) {
      setDetail(null);
      setDetailMessage('Invalid sandbox id.');
      return;
    }

    try {
      const resp = await fetch(`/v1/frontend/sandboxes/${jobId}`, {
        headers: { Accept: 'application/json' },
        cache: 'no-store',
      });
      const text = await resp.text();
      if (unmountedRef.current || seq !== detailFetchSeqRef.current || urlStateRef.current.id !== jobId) {
        return;
      }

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

      const data = JSON.parse(text) as SandboxDetail;
      setDetailMessage(null);
      setDetail(data);
    } catch {
      if (unmountedRef.current || seq !== detailFetchSeqRef.current || urlStateRef.current.id !== jobId) {
        return;
      }
      setDetail(null);
      setDetailMessage('Failed to load sandbox detail.');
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
    if (pollInFlightRef.current) {
      pollQueuedRef.current = true;
      return;
    }
    pollInFlightRef.current = true;
    const view = urlStateRef.current.view;

    try {
      if (view === 'sandboxes') {
        const res = await fetchJsonWithBytes('/v1/frontend/sandboxes');
        if (unmountedRef.current) return;
        if (!res.ok || !res.buf) {
          const applied = epochNow();
          const rec = recordPoll({
            sent: res.sent,
            received: res.received,
            applied,
            bytes: res.bytes,
            status: res.status,
          });
          schedulePaintStamp(null, rec);
          statusStore.setError(res.status, lastGoodReadMsRef.current);
          return;
        }

        const data = JSON.parse(textDecoder.decode(res.buf)) as SandboxesResponse;
        const { addedIds } = store.applySnapshot(data.sandboxes, data.summary);
        const applied = epochNow();
        lastGoodReadMsRef.current = Date.now();

        const rec = recordPoll({
          sent: res.sent,
          received: res.received,
          applied,
          bytes: res.bytes,
          status: res.status,
        });
        schedulePaintStamp(addedIds, rec);

        const totalCount = store.size();
        const readMs = lastGoodReadMsRef.current;
        const updateStatus = () => {
          if (unmountedRef.current || urlStateRef.current.view !== 'sandboxes') return;
          statusStore.setOk(
            `Live · last read ${fmtUtcClock(readMs)}`,
            `${fmtNum(totalCount)} sandboxes · ${fmtNum(dashInstrumentation.rows())} DOM rows`,
          );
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
        const res = await fetchJsonWithBytes('/v1/frontend/workers');
        if (unmountedRef.current) return;
        if (res.status === 403) {
          setWorkersForbidden(true);
          setWorkersData(null);
          const applied = epochNow();
          const rec = recordPoll({
            sent: res.sent,
            received: res.received,
            applied,
            bytes: res.bytes,
            status: 403,
          });
          schedulePaintStamp(null, rec);
          statusStore.setOk('Workers: not permitted (403) — tenant key scope', '');
          return;
        }
        if (!res.ok || !res.buf) {
          const applied = epochNow();
          const rec = recordPoll({
            sent: res.sent,
            received: res.received,
            applied,
            bytes: res.bytes,
            status: res.status,
          });
          schedulePaintStamp(null, rec);
          statusStore.setError(res.status, lastGoodReadMsRef.current);
          return;
        }

        const parsed = JSON.parse(textDecoder.decode(res.buf)) as WorkersResponse;
        setWorkersForbidden(false);
        setWorkersData(parsed);
        lastGoodReadMsRef.current = Date.now();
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
          `Live · last read ${fmtUtcClock(lastGoodReadMsRef.current)}`,
          `${fmtNum(parsed.workers?.length || 0)} workers`,
        );
      } else if (view === 'quotas') {
        const res = await fetchJsonWithBytes('/v1/frontend/quotas');
        if (unmountedRef.current) return;
        if (!res.ok || !res.buf) {
          const applied = epochNow();
          const rec = recordPoll({
            sent: res.sent,
            received: res.received,
            applied,
            bytes: res.bytes,
            status: res.status,
          });
          schedulePaintStamp(null, rec);
          statusStore.setError(res.status, lastGoodReadMsRef.current);
          return;
        }

        const parsed = JSON.parse(textDecoder.decode(res.buf)) as QuotasResponse;
        setQuotasData(parsed);
        lastGoodReadMsRef.current = Date.now();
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
          `Live · last read ${fmtUtcClock(lastGoodReadMsRef.current)}`,
          `${fmtNum(parsed.quotas?.length || 0)} tenants`,
        );
      }
    } finally {
      pollInFlightRef.current = false;
      if (!unmountedRef.current) {
        if (pollQueuedRef.current) {
          pollQueuedRef.current = false;
          void pollOnceRef.current();
        } else {
          scheduleNextPoll();
        }
      }
    }
  }, [store, statusStore, fetchSandboxDetail, scheduleNextPoll]);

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
      if (pollTimerRef.current !== null) {
        clearTimeout(pollTimerRef.current);
        pollTimerRef.current = null;
      }
    };
  }, [autoPoll, fetchSandboxDetail, pollOnce]);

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
        }
      }
      if (next.view !== prevView && autoPoll) {
        void pollOnce();
      }
    };

    window.addEventListener('popstate', onPopState);
    return () => window.removeEventListener('popstate', onPopState);
  }, [autoPoll, fetchSandboxDetail, pollOnce]);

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
      if (autoPoll) {
        void pollOnce();
      }
    },
    [autoPoll, commitUrlState, pollOnce],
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
      if (pollTimerRef.current !== null) {
        clearTimeout(pollTimerRef.current);
        pollTimerRef.current = null;
      }
      statusStore.setPaused(lastGoodReadMsRef.current);
    } else if (autoPoll) {
      void pollOnce();
    }
  }, [autoPoll, pollOnce, statusStore]);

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
                  placeholder="id or state (e.g. 0:42, running)"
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
