import { describe, expect, it } from 'vitest';
import type { DashboardUrlState } from './types';
import {
  ALL_STATES,
  isValidRfc3339Utc,
  readStateFromUrl,
  serializeStateToQuery,
  writeStateToUrl,
} from './urlState';

describe('urlState', () => {
  it('parses defaults from empty query string', () => {
    const state = readStateFromUrl('');
    expect(state.view).toBe('sandboxes');
    expect(state.q).toBe('');
    expect([...state.states]).toEqual([...ALL_STATES]);
    expect(state.sort).toBe('id:asc');
    expect(state.id).toBeNull();
    expect(state.t0).toBeNull();
    expect(state.t1).toBeNull();
    expect(serializeStateToQuery(state)).toBe('');
  });

  it('round-trips full URL state cleanly with readable colons and commas', () => {
    const original: DashboardUrlState = {
      view: 'workers',
      q: '1a',
      states: new Set(['running', 'pending']),
      sort: 'state:desc',
      id: 'job-000000000000001a',
      t0: '2026-12-01T10:00:00Z',
      t1: '2026-12-01T11:00:00Z',
    };

    const query = serializeStateToQuery(original);
    expect(query).toBe(
      '?view=workers&q=1a&states=running,pending&sort=state:desc&id=job-000000000000001a&t0=2026-12-01T10:00:00Z&t1=2026-12-01T11:00:00Z',
    );

    const parsed = readStateFromUrl(query);
    expect(parsed.view).toBe(original.view);
    expect(parsed.q).toBe(original.q);
    expect([...parsed.states]).toEqual(['running', 'pending']);
    expect(parsed.sort).toBe(original.sort);
    expect(parsed.id).toBe(original.id);
    expect(parsed.t0).toBe(original.t0);
    expect(parsed.t1).toBe(original.t1);
  });

  it('round-trips empty state selection as states=none', () => {
    const state: DashboardUrlState = {
      view: 'sandboxes',
      q: '',
      states: new Set(),
      sort: 'id:asc',
      id: null,
      t0: null,
      t1: null,
    };

    const query = serializeStateToQuery(state);
    expect(query).toBe('?states=none');

    const parsed = readStateFromUrl(query);
    expect(parsed.states.size).toBe(0);
  });

  it('falls back safely for invalid query values', () => {
    const parsed = readStateFromUrl(
      '?view=unknown&sort=invalid&states=running,bogus&t0=not-a-date&t1=2026-12-01T10:00:00+02:00',
    );
    expect(parsed.view).toBe('sandboxes');
    expect(parsed.sort).toBe('id:asc');
    expect([...parsed.states]).toEqual(['running']);
    expect(parsed.t0).toBeNull();
    expect(parsed.t1).toBeNull();
  });

  it('validates RFC 3339 UTC timestamps strictly', () => {
    expect(isValidRfc3339Utc('2026-12-01T10:00:00Z')).toBe(true);
    expect(isValidRfc3339Utc('2026-12-01T10:00:00.123Z')).toBe(true);
    expect(isValidRfc3339Utc('2026-12-01T10:00:00+00:00')).toBe(false);
    expect(isValidRfc3339Utc('2026-13-99T99:99:99Z')).toBe(false);
    expect(isValidRfc3339Utc('')).toBe(false);
  });

  it('writes URL state via history without duplicating identical entries', () => {
    window.history.replaceState(null, '', '/');
    const initialLen = window.history.length;

    const s1: DashboardUrlState = {
      view: 'quotas',
      q: '',
      states: new Set(ALL_STATES),
      sort: 'id:asc',
      id: null,
      t0: null,
      t1: null,
    };
    writeStateToUrl(s1, { replace: false });
    expect(window.location.search).toBe('?view=quotas');
    const afterPush = window.history.length;
    expect(afterPush).toBeGreaterThanOrEqual(initialLen);

    // Repeating same state is a no-op.
    writeStateToUrl(s1, { replace: false });
    expect(window.history.length).toBe(afterPush);

    // Replace updates search in place.
    writeStateToUrl({ ...s1, view: 'sandboxes', q: 'running' }, { replace: true });
    expect(window.location.search).toBe('?q=running');
    expect(window.history.length).toBe(afterPush);
  });
});
