// External sandbox store read via `useSyncExternalStore`.
// Keeps immutable row objects (preserving reference identity for unchanged rows),
// maintains an incrementally merged `id:asc` index, emits one notification per poll,
// runs chunked time-sliced filter passes so typing stays responsive, and clears row
// flashes via a single shared timer.

import type { RawSandbox, SandboxExit, SandboxSummary, SortSpec } from './types';
import { ALL_STATES } from './urlState';

export const FLASH_DURATION_MS = 700;
const SLICE_BUDGET_MS = 5;
const SLICE_CHECK_MASK = 1023;

const STATE_ORDER: Record<string, number> = {
  exited: 0,
  pending: 1,
  placed: 2,
  running: 3,
  stopped: 4,
};

const UNKNOWN_STATE_BUCKET = 5;
const BUCKET_COUNT = 6;

export interface SandboxRecord {
  readonly job_id: string;
  readonly state: string;
  readonly runtime: string;
  readonly tenant_id: number | null;
  readonly worker_id: number | null;
  readonly attempt: number | null;
  readonly epoch: number | null;
  readonly control_endpoint: string;
  readonly exit: SandboxExit | null;
  readonly _exitSig: string;
  readonly _shard: number;
  readonly _seq: number;
  readonly _idLower: string;
  readonly _stateLower: string;
  readonly _stateRank: number;
  readonly _version: number;
  readonly _stateChangedVersion: number;
  /** Internal generation marker used during diffing; never affects rendered output. */
  _seenGen: number;
}

export interface FilterSpec {
  q: string;
  states: ReadonlySet<string>;
  sort: SortSpec;
}

export interface ApplyDiffResult {
  addedIds: string[];
  changedCount: number;
  removedCount: number;
}

export interface SandboxStoreSnapshot {
  readonly total: number;
  readonly summary: SandboxSummary;
  readonly visibleItems: readonly SandboxRecord[];
  readonly isFiltering: boolean;
  readonly flashingIds: ReadonlySet<string>;
  readonly dataRevision: number;
}

function parseJobIdParts(jobId: string): [number, number] {
  const colon = jobId.indexOf(':');
  if (colon === -1) {
    return [Number.MAX_SAFE_INTEGER, Number.MAX_SAFE_INTEGER];
  }
  const shard = Number(jobId.slice(0, colon));
  const seq = Number(jobId.slice(colon + 1));
  return [
    Number.isFinite(shard) ? shard : Number.MAX_SAFE_INTEGER,
    Number.isFinite(seq) ? seq : Number.MAX_SAFE_INTEGER,
  ];
}

function exitSignature(exitObj: SandboxExit | null | undefined): string {
  if (!exitObj) return '';
  return `${exitObj.reason || ''}:${exitObj.exit_code ?? ''}:${exitObj.exit_count ?? ''}`;
}

function stateBucket(stateRank: number): number {
  return stateRank >= 0 && stateRank < UNKNOWN_STATE_BUCKET ? stateRank : UNKNOWN_STATE_BUCKET;
}

function compareByIdAsc(a: SandboxRecord, b: SandboxRecord): number {
  return a._shard - b._shard || a._seq - b._seq;
}

function filterSpecsEqual(a: FilterSpec, b: FilterSpec): boolean {
  if (a.q !== b.q || a.sort !== b.sort || a.states.size !== b.states.size) {
    return false;
  }
  for (const s of a.states) {
    if (!b.states.has(s)) return false;
  }
  return true;
}

function emptySummary(): SandboxSummary {
  return {
    total: 0,
    pending: 0,
    placed: 0,
    running: 0,
    exited: 0,
    shard_count: 0,
  };
}

function computeVisibleSync(
  sortedById: readonly SandboxRecord[],
  filter: FilterSpec,
): readonly SandboxRecord[] {
  const n = sortedById.length;
  if (n === 0 || filter.states.size === 0) {
    return [];
  }

  const query = filter.q.trim().toLowerCase();
  const useStateFilter = filter.states.size < ALL_STATES.length;
  const sort = filter.sort;

  // Fast path: full list in natural id:asc order — zero copy.
  if (!useStateFilter && !query && sort === 'id:asc') {
    return sortedById;
  }

  if (sort === 'id:asc') {
    const out: SandboxRecord[] = [];
    for (let i = 0; i < n; i++) {
      const rec = sortedById[i];
      if (useStateFilter && !filter.states.has(rec.state)) continue;
      if (query && !rec._idLower.includes(query) && !rec._stateLower.includes(query)) continue;
      out.push(rec);
    }
    return out;
  }

  if (sort === 'id:desc') {
    const out: SandboxRecord[] = [];
    for (let i = n - 1; i >= 0; i--) {
      const rec = sortedById[i];
      if (useStateFilter && !filter.states.has(rec.state)) continue;
      if (query && !rec._idLower.includes(query) && !rec._stateLower.includes(query)) continue;
      out.push(rec);
    }
    return out;
  }

  // state:asc or state:desc — bucket sort over already id:asc-ordered input preserves
  // exact (shard, seq) ascending tie-breaker in O(N) without comparison sorting.
  const buckets: SandboxRecord[][] = Array.from({ length: BUCKET_COUNT }, () => []);
  for (let i = 0; i < n; i++) {
    const rec = sortedById[i];
    if (useStateFilter && !filter.states.has(rec.state)) continue;
    if (query && !rec._idLower.includes(query) && !rec._stateLower.includes(query)) continue;
    buckets[stateBucket(rec._stateRank)].push(rec);
  }

  const out: SandboxRecord[] = [];
  if (sort === 'state:asc') {
    for (let b = 0; b < BUCKET_COUNT; b++) {
      const bucket = buckets[b];
      for (let i = 0; i < bucket.length; i++) out.push(bucket[i]);
    }
  } else {
    for (let b = BUCKET_COUNT - 1; b >= 0; b--) {
      const bucket = buckets[b];
      for (let i = 0; i < bucket.length; i++) out.push(bucket[i]);
    }
  }
  return out;
}

export class SandboxStore {
  private byId = new Map<string, SandboxRecord>();
  private sortedById: SandboxRecord[] = [];
  private summary: SandboxSummary = emptySummary();
  private filter: FilterSpec;
  private visibleItems: readonly SandboxRecord[] = [];
  private isFiltering = false;
  private flashingIds: ReadonlySet<string> = new Set();
  private dataRevision = 0;

  private gen = 0;
  private passId = 0;
  private filterTimer: ReturnType<typeof setTimeout> | null = null;
  private flashExpiry = new Map<string, number>();
  private flashTimer: ReturnType<typeof setTimeout> | null = null;

  private listeners = new Set<() => void>();
  private snapshot: SandboxStoreSnapshot;

  constructor(initialFilter?: Partial<FilterSpec>) {
    this.filter = {
      q: initialFilter?.q ?? '',
      states: new Set(initialFilter?.states ?? ALL_STATES),
      sort: initialFilter?.sort ?? 'id:asc',
    };
    this.snapshot = this.makeSnapshot();
  }

  private makeSnapshot(): SandboxStoreSnapshot {
    return {
      total: this.byId.size,
      summary: this.summary,
      visibleItems: this.visibleItems,
      isFiltering: this.isFiltering,
      flashingIds: this.flashingIds,
      dataRevision: this.dataRevision,
    };
  }

  private emit(): void {
    this.snapshot = this.makeSnapshot();
    for (const listener of this.listeners) {
      listener();
    }
  }

  subscribe = (listener: () => void): (() => void) => {
    this.listeners.add(listener);
    return () => {
      this.listeners.delete(listener);
    };
  };

  getSnapshot = (): SandboxStoreSnapshot => {
    return this.snapshot;
  };

  size(): number {
    return this.byId.size;
  }

  get(jobId: string): SandboxRecord | null {
    return this.byId.get(jobId) ?? null;
  }

  private cancelFilterPass(): void {
    this.passId += 1;
    if (this.filterTimer !== null) {
      clearTimeout(this.filterTimer);
      this.filterTimer = null;
    }
  }

  private scheduleFlashCleanup(now: number): void {
    if (this.flashTimer !== null) {
      clearTimeout(this.flashTimer);
      this.flashTimer = null;
    }
    if (this.flashExpiry.size === 0) return;

    let earliest = Infinity;
    for (const expiresAt of this.flashExpiry.values()) {
      if (expiresAt < earliest) earliest = expiresAt;
    }
    const delay = Math.max(0, Math.ceil(earliest - now));
    this.flashTimer = setTimeout(() => {
      this.flashTimer = null;
      this.expireFlashes();
    }, delay);
  }

  private expireFlashes(): void {
    const now = performance.now();
    let changed = false;
    for (const [id, expiresAt] of this.flashExpiry) {
      if (expiresAt <= now) {
        this.flashExpiry.delete(id);
        changed = true;
      }
    }
    if (changed) {
      this.flashingIds = new Set(this.flashExpiry.keys());
      this.emit();
    }
    if (this.flashExpiry.size > 0) {
      this.scheduleFlashCleanup(now);
    }
  }

  /**
   * Apply a full `/v1/frontend/sandboxes` payload as one keyed diff and emit one
   * store notification. Unchanged rows keep their exact `SandboxRecord` reference.
   */
  applySnapshot(
    rawSandboxes: readonly RawSandbox[] | null | undefined,
    summary: Partial<SandboxSummary> | null | undefined,
  ): ApplyDiffResult {
    this.cancelFilterPass();
    this.gen += 1;
    const gen = this.gen;
    const now = performance.now();

    const addedIds: string[] = [];
    const addedIdSet = new Set<string>();
    const newFlashIds: string[] = [];
    let changedCount = 0;
    let removedCount = 0;

    if (summary && typeof summary === 'object') {
      this.summary = {
        total: Number(summary.total) || 0,
        pending: Number(summary.pending) || 0,
        placed: Number(summary.placed) || 0,
        running: Number(summary.running) || 0,
        exited: Number(summary.exited) || 0,
        shard_count: Number(summary.shard_count) || 0,
      };
    }

    const list = Array.isArray(rawSandboxes) ? rawSandboxes : [];
    for (let i = 0; i < list.length; i++) {
      const raw = list[i];
      const id = raw.job_id;
      if (!id) continue;

      const state = raw.state || '';
      const runtime = raw.runtime || '';
      const tenantId = raw.tenant_id ?? null;
      const workerId = raw.worker_id ?? null;
      const attempt = raw.attempt ?? null;
      const epoch = raw.epoch ?? null;
      const controlEndpoint = raw.control_endpoint || '';
      const exitObj = raw.exit ?? null;
      const exitSig = exitSignature(exitObj);

      const existing = this.byId.get(id);
      if (!existing) {
        const [shard, seq] = parseJobIdParts(id);
        const rec: SandboxRecord = {
          job_id: id,
          state,
          runtime,
          tenant_id: tenantId,
          worker_id: workerId,
          attempt,
          epoch,
          control_endpoint: controlEndpoint,
          exit: exitObj,
          _exitSig: exitSig,
          _shard: shard,
          _seq: seq,
          _idLower: id.toLowerCase(),
          _stateLower: state.toLowerCase(),
          _stateRank: STATE_ORDER[state] ?? 99,
          _version: 1,
          _stateChangedVersion: 0,
          _seenGen: gen,
        };
        this.byId.set(id, rec);
        addedIds.push(id);
        addedIdSet.add(id);
      } else {
        const stateChanged = existing.state !== state;
        const dirty =
          stateChanged ||
          existing.runtime !== runtime ||
          existing.tenant_id !== tenantId ||
          existing.worker_id !== workerId ||
          existing.attempt !== attempt ||
          existing.epoch !== epoch ||
          existing.control_endpoint !== controlEndpoint ||
          existing._exitSig !== exitSig;

        if (dirty) {
          const nextVersion = existing._version + 1;
          const nextRec: SandboxRecord = {
            job_id: id,
            state,
            runtime,
            tenant_id: tenantId,
            worker_id: workerId,
            attempt,
            epoch,
            control_endpoint: controlEndpoint,
            exit: exitObj,
            _exitSig: exitSig,
            _shard: existing._shard,
            _seq: existing._seq,
            _idLower: existing._idLower,
            _stateLower: state.toLowerCase(),
            _stateRank: STATE_ORDER[state] ?? 99,
            _version: nextVersion,
            _stateChangedVersion: stateChanged ? nextVersion : existing._stateChangedVersion,
            _seenGen: gen,
          };
          this.byId.set(id, nextRec);
          if (stateChanged) {
            newFlashIds.push(id);
          }
          changedCount += 1;
        } else {
          // Exact same object reference kept for unchanged rows.
          existing._seenGen = gen;
        }
      }
    }

    for (const [id, rec] of this.byId) {
      if (rec._seenGen !== gen) {
        this.byId.delete(id);
        if (this.flashExpiry.delete(id)) {
          // Removed rows should not linger in flashingIds.
        }
        removedCount += 1;
      }
    }

    // Incrementally maintain `sortedById` in O(N) instead of re-sorting 100k items.
    if (this.sortedById.length === 0) {
      const initial = Array.from(this.byId.values());
      initial.sort(compareByIdAsc);
      this.sortedById = initial;
    } else if (addedIds.length === 0 && removedCount === 0 && changedCount === 0) {
      // Nothing in the row set changed; keep `sortedById` reference as-is.
    } else if (addedIds.length === 0 && removedCount === 0) {
      const next = new Array<SandboxRecord>(this.sortedById.length);
      for (let i = 0; i < this.sortedById.length; i++) {
        const old = this.sortedById[i];
        next[i] = this.byId.get(old.job_id) ?? old;
      }
      this.sortedById = next;
    } else {
      const kept: SandboxRecord[] = [];
      for (let i = 0; i < this.sortedById.length; i++) {
        const old = this.sortedById[i];
        const current = this.byId.get(old.job_id);
        if (current !== undefined) {
          kept.push(current);
        }
      }
      const addedRecords: SandboxRecord[] = [];
      for (const id of addedIdSet) {
        const rec = this.byId.get(id);
        if (rec) addedRecords.push(rec);
      }
      addedRecords.sort(compareByIdAsc);

      // Linear two-pointer merge of two already-sorted arrays.
      const merged = new Array<SandboxRecord>(kept.length + addedRecords.length);
      let i = 0;
      let j = 0;
      let k = 0;
      while (i < kept.length && j < addedRecords.length) {
        if (compareByIdAsc(kept[i], addedRecords[j]) <= 0) {
          merged[k++] = kept[i++];
        } else {
          merged[k++] = addedRecords[j++];
        }
      }
      while (i < kept.length) merged[k++] = kept[i++];
      while (j < addedRecords.length) merged[k++] = addedRecords[j++];
      this.sortedById = merged;
    }

    // Update flashing set and single shared expiry timer.
    let flashChanged = false;
    for (const [id, expiresAt] of this.flashExpiry) {
      if (expiresAt <= now) {
        this.flashExpiry.delete(id);
        flashChanged = true;
      }
    }
    if (newFlashIds.length > 0) {
      const expiry = now + FLASH_DURATION_MS;
      for (let i = 0; i < newFlashIds.length; i++) {
        this.flashExpiry.set(newFlashIds[i], expiry);
      }
      flashChanged = true;
    }
    if (flashChanged || removedCount > 0) {
      this.flashingIds = new Set(this.flashExpiry.keys());
      this.scheduleFlashCleanup(now);
    }

    this.visibleItems = computeVisibleSync(this.sortedById, this.filter);
    this.isFiltering = false;
    this.dataRevision += 1;
    this.emit();

    return { addedIds, changedCount, removedCount };
  }

  /**
   * Update filter/state/sort view parameters using chunked time-sliced work
   * bounded to ~5ms per slice so interactive typing never stalls.
   */
  setFilter(next: FilterSpec): void {
    if (filterSpecsEqual(this.filter, next)) {
      return;
    }
    this.filter = {
      q: next.q,
      states: new Set(next.states),
      sort: next.sort,
    };
    this.cancelFilterPass();
    const passId = this.passId;

    const source = this.sortedById;
    const n = source.length;
    const states = this.filter.states;
    const sort = this.filter.sort;
    const query = this.filter.q.trim().toLowerCase();
    const useStateFilter = states.size < ALL_STATES.length;

    if (n === 0 || states.size === 0) {
      this.visibleItems = [];
      this.isFiltering = false;
      this.emit();
      return;
    }

    if (!useStateFilter && !query && sort === 'id:asc') {
      this.visibleItems = source;
      this.isFiltering = false;
      this.emit();
      return;
    }

    const isStateSort = sort === 'state:asc' || sort === 'state:desc';
    const isReverseId = sort === 'id:desc';
    const matched: SandboxRecord[] = [];
    const buckets: SandboxRecord[][] | null = isStateSort
      ? Array.from({ length: BUCKET_COUNT }, () => [])
      : null;

    let idx = isReverseId ? n - 1 : 0;

    const finish = () => {
      if (passId !== this.passId) return;
      if (buckets) {
        const out: SandboxRecord[] = [];
        if (sort === 'state:asc') {
          for (let b = 0; b < BUCKET_COUNT; b++) {
            const bucket = buckets[b];
            for (let i = 0; i < bucket.length; i++) out.push(bucket[i]);
          }
        } else {
          for (let b = BUCKET_COUNT - 1; b >= 0; b--) {
            const bucket = buckets[b];
            for (let i = 0; i < bucket.length; i++) out.push(bucket[i]);
          }
        }
        this.visibleItems = out;
      } else {
        this.visibleItems = matched;
      }
      this.isFiltering = false;
      this.emit();
    };

    const runSlice = (isFirstSlice: boolean) => {
      this.filterTimer = null;
      if (passId !== this.passId) return;

      const sliceStart = performance.now();
      let checked = 0;

      if (isReverseId) {
        while (idx >= 0) {
          const rec = source[idx--];
          if (
            (!useStateFilter || states.has(rec.state)) &&
            (!query || rec._idLower.includes(query) || rec._stateLower.includes(query))
          ) {
            matched.push(rec);
          }
          checked += 1;
          if (
            (checked & SLICE_CHECK_MASK) === 0 &&
            performance.now() - sliceStart >= SLICE_BUDGET_MS
          ) {
            if (isFirstSlice && !this.isFiltering) {
              this.isFiltering = true;
              this.emit();
            }
            this.filterTimer = setTimeout(() => runSlice(false), 0);
            return;
          }
        }
      } else {
        while (idx < n) {
          const rec = source[idx++];
          if (
            (!useStateFilter || states.has(rec.state)) &&
            (!query || rec._idLower.includes(query) || rec._stateLower.includes(query))
          ) {
            if (buckets) {
              buckets[stateBucket(rec._stateRank)].push(rec);
            } else {
              matched.push(rec);
            }
          }
          checked += 1;
          if (
            (checked & SLICE_CHECK_MASK) === 0 &&
            performance.now() - sliceStart >= SLICE_BUDGET_MS
          ) {
            if (isFirstSlice && !this.isFiltering) {
              this.isFiltering = true;
              this.emit();
            }
            this.filterTimer = setTimeout(() => runSlice(false), 0);
            return;
          }
        }
      }

      finish();
    };

    runSlice(true);
  }

  dispose(): void {
    this.cancelFilterPass();
    if (this.flashTimer !== null) {
      clearTimeout(this.flashTimer);
      this.flashTimer = null;
    }
    this.listeners.clear();
  }
}
