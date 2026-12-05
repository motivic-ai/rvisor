export interface AnsiSpan {
  text: string;
  color?: string;
  bgColor?: string;
  bold?: boolean;
  dim?: boolean;
  italic?: boolean;
  underline?: boolean;
}

const ANSI_FG: Record<number, string> = {
  30: '#5C5C6E',
  31: '#FCA5A5',
  32: '#6EE7B7',
  33: '#FDE68A',
  34: '#93C5FD',
  35: '#C4B5FD',
  36: '#67E8F9',
  37: '#E4E4EE',
  90: '#717184',
  91: '#F87171',
  92: '#34D399',
  93: '#FBBF24',
  94: '#60A5FA',
  95: '#F472B6',
  96: '#A5F3FC',
  97: '#FAFAFC',
};

const ANSI_BG: Record<number, string> = {
  40: 'rgba(92, 92, 110, 0.28)',
  41: 'rgba(252, 165, 165, 0.16)',
  42: 'rgba(110, 231, 183, 0.16)',
  43: 'rgba(253, 230, 138, 0.16)',
  44: 'rgba(147, 197, 253, 0.16)',
  45: 'rgba(196, 181, 253, 0.16)',
  46: 'rgba(103, 232, 249, 0.16)',
  47: 'rgba(250, 250, 252, 0.14)',
};

// Matches CSI SGR sequences: ESC [ params m
// eslint-disable-next-line no-control-regex
const SGR_REGEX = /\u001b\[([0-9;]*)m/g;

export function parseAnsi(input: string): AnsiSpan[] {
  const spans: AnsiSpan[] = [];
  let lastIndex = 0;
  let state: Omit<AnsiSpan, 'text'> = {};

  SGR_REGEX.lastIndex = 0;
  let match: RegExpExecArray | null;
  while ((match = SGR_REGEX.exec(input)) !== null) {
    if (match.index > lastIndex) {
      spans.push({ text: input.slice(lastIndex, match.index), ...state });
    }
    const raw = match[1];
    const codes = raw === '' ? [0] : raw.split(';').map((n) => Number.parseInt(n, 10));
    for (const code of codes) {
      if (Number.isNaN(code) || code === 0) {
        state = {};
      } else if (code === 1) {
        state = { ...state, bold: true };
      } else if (code === 2) {
        state = { ...state, dim: true };
      } else if (code === 3) {
        state = { ...state, italic: true };
      } else if (code === 4) {
        state = { ...state, underline: true };
      } else if (code === 22) {
        state = { ...state, bold: false, dim: false };
      } else if (code === 39) {
        state = { ...state, color: undefined };
      } else if (code === 49) {
        state = { ...state, bgColor: undefined };
      } else if (ANSI_FG[code]) {
        state = { ...state, color: ANSI_FG[code] };
      } else if (ANSI_BG[code]) {
        state = { ...state, bgColor: ANSI_BG[code] };
      }
    }
    lastIndex = SGR_REGEX.lastIndex;
  }

  if (lastIndex < input.length) {
    spans.push({ text: input.slice(lastIndex), ...state });
  }

  return spans.length > 0 ? spans : [{ text: input }];
}

export function stripAnsi(input: string): string {
  SGR_REGEX.lastIndex = 0;
  return input.replace(SGR_REGEX, '');
}

export interface CompiledLogFilter {
  regex: RegExp | null;
  error: string | null;
}

export function compileLogFilter(pattern: string): CompiledLogFilter {
  const trimmed = pattern.trim();
  if (!trimmed) {
    return { regex: null, error: null };
  }
  try {
    return { regex: new RegExp(trimmed, 'i'), error: null };
  } catch (err) {
    return {
      regex: null,
      error: err instanceof Error ? err.message : 'Invalid regular expression',
    };
  }
}

export function matchesLogFilter(line: string, regex: RegExp | null): boolean {
  if (!regex) return true;
  return regex.test(stripAnsi(line));
}
