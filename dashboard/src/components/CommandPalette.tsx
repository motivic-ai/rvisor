import { useEffect, useMemo, useRef, useState } from 'react';

export interface CommandItem {
  id: string;
  group: string;
  label: string;
  subtitle?: string;
  keywords?: string;
  onSelect: () => void;
}

interface CommandPaletteProps {
  open: boolean;
  items: CommandItem[];
  onClose: () => void;
}

function fuzzyScore(query: string, text: string): number {
  const q = query.trim().toLowerCase();
  if (!q) return 1;
  const hay = text.toLowerCase();
  const idx = hay.indexOf(q);
  if (idx !== -1) {
    return 100 - idx;
  }
  let qi = 0;
  let score = 0;
  for (let hi = 0; hi < hay.length && qi < q.length; hi++) {
    if (hay[hi] === q[qi]) {
      qi += 1;
      score += 4;
    }
  }
  return qi === q.length ? score : -1;
}

export function CommandPalette({ open, items, onClose }: CommandPaletteProps) {
  const [query, setQuery] = useState('');
  const [activeIndex, setActiveIndex] = useState(0);
  const inputRef = useRef<HTMLInputElement | null>(null);

  useEffect(() => {
    if (open) {
      setQuery('');
      setActiveIndex(0);
      setTimeout(() => inputRef.current?.focus(), 0);
    }
  }, [open]);

  const filtered = useMemo(() => {
    const scored = items
      .map((item) => {
        const corpus = `${item.group} ${item.label} ${item.subtitle ?? ''} ${item.keywords ?? ''}`;
        return { item, score: fuzzyScore(query, corpus) };
      })
      .filter((entry) => entry.score >= 0);
    scored.sort((a, b) => b.score - a.score);
    return scored.slice(0, 30).map((s) => s.item);
  }, [items, query]);

  useEffect(() => {
    setActiveIndex(0);
  }, [query]);

  if (!open) return null;

  const handleKeyDown = (e: React.KeyboardEvent) => {
    if (e.key === 'Escape') {
      e.preventDefault();
      onClose();
    } else if (e.key === 'ArrowDown') {
      e.preventDefault();
      setActiveIndex((prev) => (filtered.length > 0 ? (prev + 1) % filtered.length : 0));
    } else if (e.key === 'ArrowUp') {
      e.preventDefault();
      setActiveIndex((prev) => (filtered.length > 0 ? (prev - 1 + filtered.length) % filtered.length : 0));
    } else if (e.key === 'Enter') {
      e.preventDefault();
      const chosen = filtered[activeIndex];
      if (chosen) {
        chosen.onSelect();
        onClose();
      }
    }
  };

  return (
    <div
      className="modal-backdrop"
      role="dialog"
      aria-modal="true"
      aria-label="Command palette"
      onClick={onClose}
    >
      <div
        className="modal-prismatic"
        onClick={(e) => e.stopPropagation()}
        onKeyDown={handleKeyDown}
      >
        <div className="cmdk-input-wrap">
          <input
            ref={inputRef}
            className="cmdk-input"
            type="text"
            value={query}
            onChange={(e) => setQuery(e.target.value)}
            placeholder="Search sandboxes, apps, snapshots, secrets, workers, or actions…"
            aria-label="Command search"
          />
          <span className="kbd">ESC</span>
        </div>

        <div className="cmdk-list" role="listbox" aria-label="Command results">
          {filtered.length === 0 ? (
            <div className="empty-state" style={{ margin: 8 }}>
              No matching resources or commands.
            </div>
          ) : (
            filtered.map((item, idx) => (
              <button
                key={item.id}
                type="button"
                role="option"
                aria-selected={idx === activeIndex}
                className={`cmdk-item${idx === activeIndex ? ' active' : ''}`}
                onMouseEnter={() => setActiveIndex(idx)}
                onClick={() => {
                  item.onSelect();
                  onClose();
                }}
              >
                <div className="flex-col" style={{ gap: 2 }}>
                  <span>{item.label}</span>
                  {item.subtitle && (
                    <span className="mono text-muted" style={{ fontSize: 11 }}>
                      {item.subtitle}
                    </span>
                  )}
                </div>
                <span className="badge">{item.group}</span>
              </button>
            ))
          )}
        </div>
      </div>
    </div>
  );
}
