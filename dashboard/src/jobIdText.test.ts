import { describe, expect, it } from 'vitest';
import vectors from '../../crates/rvisor-protocol/tests/data/id_text_vectors.txt?raw';
import { jobIdText, workerIdText } from './jobIdText';

describe('jobIdText', () => {
  it('writes every accepted job line of the vectors shared with rvisor-protocol', () => {
    const texts: string[] = [];
    for (const line of vectors.split('\n')) {
      if (!line.startsWith('job ')) continue;
      const [, shard, sequence, ...rest] = line.split(' ');
      const text: string = JSON.parse(rest.join(' '));
      expect(jobIdText(Number(shard), BigInt(sequence))).toBe(text);
      texts.push(text);
    }
    expect(texts.length).toBeGreaterThan(0);
  });

  it('sorts as (shard, sequence)', () => {
    const ids = [jobIdText(0, 2), jobIdText(0, 10), jobIdText(0, 2n ** 64n - 1n), jobIdText(1, 1)];
    expect([...ids].reverse().sort()).toEqual(ids);
  });
});

describe('workerIdText', () => {
  it('writes every accepted worker line of the vectors shared with rvisor-protocol', () => {
    const texts: string[] = [];
    for (const line of vectors.split('\n')) {
      if (!line.startsWith('worker ')) continue;
      const [, id, ...rest] = line.split(' ');
      const text: string = JSON.parse(rest.join(' '));
      expect(workerIdText(BigInt(id))).toBe(text);
      texts.push(text);
    }
    expect(texts.length).toBeGreaterThan(0);
  });
});
