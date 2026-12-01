// URL-backed view state (no localStorage). Supports copyable links & back/forward.

import type { DashboardUrlState, SandboxState, SortSpec, ViewName } from './types';

export const ALL_STATES: readonly SandboxState[] = [
  'running',
  'pending',
  'placed',
  'stopped',
  'exited',
];

const VALID_VIEWS = new Set<string>(['sandboxes', 'workers', 'quotas']);
const VALID_SORTS = new Set<string>(['id:asc', 'id:desc', 'state:asc', 'state:desc']);
const VALID_STATE_SET = new Set<string>(ALL_STATES);

const RFC3339_UTC_RE = /^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d{1,9})?Z$/;

export function formatRfc3339Utc(date: Date): string {
  return date.toISOString().replace(/\.\d{3}Z$/, 'Z');
}

export function isValidRfc3339Utc(value: unknown): value is string {
  return typeof value === 'string' && RFC3339_UTC_RE.test(value) && !Number.isNaN(Date.parse(value));
}

export function defaultTimeRange(minutes = 60): { t0: string; t1: string } {
  const end = new Date();
  const start = new Date(end.getTime() - minutes * 60_000);
  return {
    t0: formatRfc3339Utc(start),
    t1: formatRfc3339Utc(end),
  };
}

export function readStateFromUrl(
  search: string = typeof window !== 'undefined' ? window.location.search : '',
): DashboardUrlState {
  const params = new URLSearchParams(search);

  const rawView = params.get('view') || 'sandboxes';
  const view: ViewName = VALID_VIEWS.has(rawView) ? (rawView as ViewName) : 'sandboxes';

  const q = params.get('q') || '';

  const rawStates = params.get('states');
  let states: Set<string>;
  if (rawStates === null) {
    states = new Set(ALL_STATES);
  } else if (rawStates === 'none' || rawStates.trim() === '') {
    states = new Set();
  } else {
    states = new Set();
    for (const part of rawStates.split(',')) {
      const s = part.trim().toLowerCase();
      if (VALID_STATE_SET.has(s)) {
        states.add(s);
      }
    }
  }

  const rawSort = params.get('sort') || 'id:asc';
  const sort: SortSpec = VALID_SORTS.has(rawSort) ? (rawSort as SortSpec) : 'id:asc';

  const rawId = params.get('id');
  const id = rawId && rawId.trim() ? rawId.trim() : null;

  const rawT0 = params.get('t0');
  const rawT1 = params.get('t1');
  const t0 = rawT0 && isValidRfc3339Utc(rawT0) ? rawT0 : null;
  const t1 = rawT1 && isValidRfc3339Utc(rawT1) ? rawT1 : null;

  return { view, q, states, sort, id, t0, t1 };
}

function encodeValue(val: string): string {
  return encodeURIComponent(val).replace(/%3A/g, ':').replace(/%2C/g, ',');
}

export function serializeStateToQuery(state: DashboardUrlState): string {
  const parts: string[] = [];
  if (state.view && state.view !== 'sandboxes') {
    parts.push(`view=${encodeValue(state.view)}`);
  }
  if (state.q) {
    parts.push(`q=${encodeValue(state.q)}`);
  }
  if (state.states && state.states.size !== ALL_STATES.length) {
    if (state.states.size === 0) {
      parts.push('states=none');
    } else {
      const ordered = ALL_STATES.filter((s) => state.states.has(s));
      parts.push(`states=${encodeValue(ordered.join(','))}`);
    }
  }
  if (state.sort && state.sort !== 'id:asc') {
    parts.push(`sort=${encodeValue(state.sort)}`);
  }
  if (state.id) {
    parts.push(`id=${encodeValue(state.id)}`);
  }
  if (state.t0) {
    parts.push(`t0=${encodeValue(state.t0)}`);
  }
  if (state.t1) {
    parts.push(`t1=${encodeValue(state.t1)}`);
  }
  return parts.length > 0 ? `?${parts.join('&')}` : '';
}

export function writeStateToUrl(
  state: DashboardUrlState,
  options: { replace?: boolean } = {},
): void {
  if (typeof window === 'undefined') return;
  const { replace = false } = options;
  const query = serializeStateToQuery(state);
  const current = window.location.search || '';
  if (query === current) {
    return;
  }
  const nextUrl = `${window.location.pathname}${query}${window.location.hash}`;
  if (replace) {
    window.history.replaceState(null, '', nextUrl);
  } else {
    window.history.pushState(null, '', nextUrl);
  }
}
