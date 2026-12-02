const ALPHABET = '0123456789abcdefghjkmnpqrstvwxyz';

/** Text form of the job id `(shard, sequence)` as the API writes it; the tests build ids with it. */
export function jobIdText(shard: number, sequence: number | bigint): string {
  let value = (BigInt(shard) << 64n) | BigInt(sequence);
  let out = '';
  for (let i = 0; i < 16; i++) {
    out = ALPHABET[Number(value & 31n)] + out;
    value >>= 5n;
  }
  return `job-${out}`;
}

/** Text form of the worker id `id` as the API writes it. */
export function workerIdText(id: number | bigint): string {
  let value = BigInt(id);
  let out = '';
  for (let i = 0; i < 13; i++) {
    out = ALPHABET[Number(value & 31n)] + out;
    value >>= 5n;
  }
  return `worker-${out}`;
}
