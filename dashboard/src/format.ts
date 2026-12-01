const numberFmt = new Intl.NumberFormat('en-US');

export function fmtNum(n: unknown): string {
  return typeof n === 'number' && Number.isFinite(n) ? numberFmt.format(n) : '—';
}

export function fmtUtcClock(epochMs: number): string {
  if (!epochMs) return 'never';
  const d = new Date(epochMs);
  return `${d.toISOString().slice(11, 19)} UTC`;
}
