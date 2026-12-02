import { useVirtualizer } from '@tanstack/react-virtual';
import {
  type KeyboardEvent,
  type MouseEvent,
  useCallback,
  useEffect,
  useRef,
} from 'react';
import { bindViewAccessors, type VisibleRange } from '../metrics';
import type { SandboxRecord } from '../store';
import type { SortSpec } from '../types';
import { SandboxRow, sandboxRowElementId } from './SandboxRow';

export const ROW_HEIGHT = 28;
const OVERSCAN = 10;

const estimateRowSize = () => ROW_HEIGHT;
const initialViewportRect = { width: 1200, height: 600 };

export interface SandboxGridProps {
  items: readonly SandboxRecord[];
  flashingIds: ReadonlySet<string>;
  selectedId: string | null;
  sort: SortSpec;
  scrollToSelectedSeq: number;
  onSelect: (jobId: string) => void;
  onToggleSort: (col: 'id' | 'state') => void;
}

export function SandboxGrid({
  items,
  flashingIds,
  selectedId,
  sort,
  scrollToSelectedSeq,
  onSelect,
  onToggleSort,
}: SandboxGridProps) {
  const viewportRef = useRef<HTMLDivElement | null>(null);
  const rowsRef = useRef<HTMLDivElement | null>(null);
  const rangeRef = useRef<VisibleRange>({ start: 0, end: 0 });
  const selectedIdxCacheRef = useRef<number>(-1);

  const getScrollElement = useCallback(() => viewportRef.current, []);

  const virtualizer = useVirtualizer({
    count: items.length,
    getScrollElement,
    estimateSize: estimateRowSize,
    overscan: OVERSCAN,
    initialRect: initialViewportRect,
  });

  const virtualItems = virtualizer.getVirtualItems();
  const totalHeight = virtualizer.getTotalSize();

  if (virtualItems.length === 0) {
    rangeRef.current = { start: 0, end: 0 };
  } else {
    rangeRef.current = {
      start: virtualItems[0].index,
      end: virtualItems[virtualItems.length - 1].index + 1,
    };
  }

  useEffect(() => {
    bindViewAccessors({
      rows: () => (rowsRef.current ? rowsRef.current.childElementCount : 0),
      visibleRange: () => ({
        start: rangeRef.current.start,
        end: rangeRef.current.end,
      }),
    });
  }, []);

  // Clamp scrollTop only when list shrinks past current scroll offset.
  useEffect(() => {
    const vp = viewportRef.current;
    if (!vp) return;
    const viewHeight = vp.clientHeight || initialViewportRect.height;
    const maxScroll = Math.max(0, items.length * ROW_HEIGHT - viewHeight);
    if (vp.scrollTop > maxScroll) {
      vp.scrollTop = maxScroll;
    }
  }, [items.length]);

  const findSelectedIndex = useCallback((): number => {
    if (selectedId === null) return -1;
    const cached = selectedIdxCacheRef.current;
    if (cached >= 0 && cached < items.length && items[cached].job_id === selectedId) {
      return cached;
    }
    for (let i = 0; i < items.length; i++) {
      if (items[i].job_id === selectedId) {
        selectedIdxCacheRef.current = i;
        return i;
      }
    }
    selectedIdxCacheRef.current = -1;
    return -1;
  }, [items, selectedId]);

  const scrollIndexIntoView = useCallback((idx: number) => {
    const vp = viewportRef.current;
    if (!vp) return;
    const viewHeight = vp.clientHeight || initialViewportRect.height;
    const top = idx * ROW_HEIGHT;
    const bottom = top + ROW_HEIGHT;
    const viewTop = vp.scrollTop;
    const viewBottom = viewTop + viewHeight;
    const prevTop = viewTop;

    if (top < viewTop) {
      vp.scrollTop = top;
    } else if (bottom > viewBottom) {
      vp.scrollTop = Math.max(0, bottom - viewHeight);
    }
    if (vp.scrollTop !== prevTop) {
      vp.dispatchEvent(new Event('scroll'));
    }
  }, []);

  // Scroll selected row into view on initial URL load or popstate.
  const lastHandledScrollSeqRef = useRef<number>(0);
  useEffect(() => {
    if (scrollToSelectedSeq === 0 || scrollToSelectedSeq === lastHandledScrollSeqRef.current) {
      return;
    }
    if (!selectedId || items.length === 0) return;
    const idx = findSelectedIndex();
    if (idx >= 0) {
      lastHandledScrollSeqRef.current = scrollToSelectedSeq;
      scrollIndexIntoView(idx);
    }
  }, [scrollToSelectedSeq, selectedId, items, findSelectedIndex, scrollIndexIntoView]);

  const handleRowsClick = useCallback(
    (ev: MouseEvent<HTMLDivElement>) => {
      const target = ev.target as HTMLElement | null;
      const row = target?.closest<HTMLElement>('.vgrid-data-row');
      const jobId = row?.dataset.jobId;
      if (!jobId) return;
      viewportRef.current?.focus({ preventScroll: true });
      onSelect(jobId);
    },
    [onSelect],
  );

  const handleKeyDown = useCallback(
    (ev: KeyboardEvent<HTMLDivElement>) => {
      const n = items.length;
      if (n === 0) return;

      const vp = viewportRef.current;
      const viewHeight = vp?.clientHeight || initialViewportRect.height;
      const scrollTop = vp?.scrollTop || 0;
      const firstVisible = Math.min(
        Math.max(0, Math.floor(scrollTop / ROW_HEIGHT)),
        Math.max(0, n - 1),
      );
      const foundIdx = findSelectedIndex();
      const currentIdx = foundIdx >= 0 ? foundIdx : undefined;
      const pageRows = Math.max(1, Math.floor(viewHeight / ROW_HEIGHT) - 1);
      let targetIdx: number | null = null;

      switch (ev.key) {
        case 'ArrowDown':
          targetIdx = currentIdx === undefined ? firstVisible : Math.min(n - 1, currentIdx + 1);
          break;
        case 'ArrowUp':
          targetIdx = currentIdx === undefined ? firstVisible : Math.max(0, currentIdx - 1);
          break;
        case 'PageDown':
          targetIdx =
            currentIdx === undefined
              ? Math.min(n - 1, firstVisible + pageRows)
              : Math.min(n - 1, currentIdx + pageRows);
          break;
        case 'PageUp':
          targetIdx =
            currentIdx === undefined
              ? Math.max(0, firstVisible - pageRows)
              : Math.max(0, currentIdx - pageRows);
          break;
        case 'Home':
          targetIdx = 0;
          break;
        case 'End':
          targetIdx = n - 1;
          break;
        default:
          return;
      }

      ev.preventDefault();
      const targetItem = items[targetIdx];
      if (!targetItem) return;
      scrollIndexIntoView(targetIdx);
      onSelect(targetItem.job_id);
    },
    [items, findSelectedIndex, scrollIndexIntoView, onSelect],
  );

  const [sortCol, sortDir] = sort.split(':') as ['id' | 'state', 'asc' | 'desc'];
  const idAriaSort = sortCol === 'id' ? (sortDir === 'desc' ? 'descending' : 'ascending') : 'none';
  const stateAriaSort =
    sortCol === 'state' ? (sortDir === 'desc' ? 'descending' : 'ascending') : 'none';

  let activeDescendantId: string | undefined;
  if (selectedId !== null) {
    for (let i = 0; i < virtualItems.length; i++) {
      const item = items[virtualItems[i].index];
      if (item && item.job_id === selectedId) {
        activeDescendantId = sandboxRowElementId(item.job_id);
        break;
      }
    }
  }

  return (
    <div className="inventory-pane">
      <div
        id="sandbox-grid"
        className="vgrid"
        role="grid"
        aria-label="Sandboxes"
        aria-rowcount={items.length + 1}
      >
        <div className="vgrid-header" role="rowgroup">
          <div className="vgrid-row vgrid-header-row" role="row" aria-rowindex={1}>
            <div className="vgrid-cell col-id" role="columnheader" aria-sort={idAriaSort}>
              <button
                type="button"
                className="sort-btn"
                data-sort-col="id"
                onClick={() => onToggleSort('id')}
              >
                <span>ID</span>
                <span className="sort-ind" aria-hidden="true">
                  {sortCol === 'id' ? (sortDir === 'desc' ? '↓' : '↑') : ''}
                </span>
              </button>
            </div>
            <div className="vgrid-cell col-state" role="columnheader" aria-sort={stateAriaSort}>
              <button
                type="button"
                className="sort-btn"
                data-sort-col="state"
                onClick={() => onToggleSort('state')}
              >
                <span>State</span>
                <span className="sort-ind" aria-hidden="true">
                  {sortCol === 'state' ? (sortDir === 'desc' ? '↓' : '↑') : ''}
                </span>
              </button>
            </div>
            <div className="vgrid-cell col-runtime" role="columnheader">
              Runtime
            </div>
            <div className="vgrid-cell col-tenant num" role="columnheader">
              Tenant
            </div>
            <div className="vgrid-cell col-worker num" role="columnheader">
              Worker
            </div>
            <div className="vgrid-cell col-attempt num" role="columnheader">
              Attempt
            </div>
            <div className="vgrid-cell col-epoch num" role="columnheader">
              Epoch
            </div>
            <div className="vgrid-cell col-endpoint" role="columnheader">
              Control endpoint
            </div>
            <div className="vgrid-cell col-exit" role="columnheader">
              Exit
            </div>
          </div>
        </div>
        <div
          id="vgrid-viewport"
          ref={viewportRef}
          className="vgrid-viewport"
          tabIndex={0}
          aria-label="Sandbox rows"
          aria-activedescendant={activeDescendantId}
          onKeyDown={handleKeyDown}
        >
          <div
            id="vgrid-spacer"
            className="vgrid-spacer"
            aria-hidden="true"
            style={{ height: `${totalHeight}px` }}
          />
          <div
            id="vgrid-rows"
            ref={rowsRef}
            className="vgrid-rows"
            role="rowgroup"
            onClick={handleRowsClick}
          >
            {virtualItems.map((virtualRow) => {
              const item = items[virtualRow.index];
              if (!item) return null;
              return (
                <SandboxRow
                  key={item.job_id}
                  item={item}
                  rowIndex={virtualRow.index}
                  start={virtualRow.start}
                  isSelected={item.job_id === selectedId}
                  isFlashing={flashingIds.has(item.job_id)}
                />
              );
            })}
          </div>
        </div>
      </div>
      <div id="sandbox-empty" className="empty-state" hidden={items.length > 0}>
        No matching sandboxes.
      </div>
    </div>
  );
}
