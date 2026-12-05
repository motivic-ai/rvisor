import { describe, expect, it } from 'vitest';
import { compileLogFilter, matchesLogFilter, parseAnsi, stripAnsi } from './ansi';

describe('ANSI parser & log regex filter', () => {
  it('parses SGR foreground colors, bold, and resets into spans', () => {
    const line = '\u001b[1;36m[warden]\u001b[0m ready \u001b[31mERR\u001b[0m';
    const spans = parseAnsi(line);
    expect(spans).toHaveLength(3);
    expect(spans[0]).toMatchObject({ text: '[warden]', bold: true, color: '#67E8F9' });
    expect(spans[1]).toMatchObject({ text: ' ready ' });
    expect(spans[1].color).toBeUndefined();
    expect(spans[2]).toMatchObject({ text: 'ERR', color: '#FCA5A5' });
  });

  it('strips ANSI escape codes cleanly', () => {
    expect(stripAnsi('\u001b[32mPASS\u001b[0m 18 tests')).toBe('PASS 18 tests');
  });

  it('compiles valid regexes case-insensitively and matches stripped text', () => {
    const compiled = compileLogFilter('pass\\s+18');
    expect(compiled.error).toBeNull();
    expect(compiled.regex).not.toBeNull();
    expect(matchesLogFilter('\u001b[32mPASS\u001b[0m 18 tests', compiled.regex)).toBe(true);
    expect(matchesLogFilter('FAIL 1 test', compiled.regex)).toBe(false);
  });

  it('handles invalid regex syntax safely without throwing', () => {
    const compiled = compileLogFilter('[unclosed(');
    expect(compiled.regex).toBeNull();
    expect(compiled.error).toBeTruthy();
    expect(matchesLogFilter('anything', compiled.regex)).toBe(true);
  });
});
