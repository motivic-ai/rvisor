"""Summarize all verified samples by platform, retaining failed and incomplete cells."""
import argparse
from collections import defaultdict
import json
from pathlib import Path
from statistics import median

ROWS = [
    ('7zip', 'compress_mips', '7-Zip compress (MIPS)'), ('7zip', 'decompress_mips', '7-Zip decompress (MIPS)'),
    ('stream', 'copy_mb_s', 'STREAM Copy (MB/s)'), ('stream', 'scale_mb_s', 'STREAM Scale (MB/s)'),
    ('stream', 'add_mb_s', 'STREAM Add (MB/s)'), ('stream', 'triad_mb_s', 'STREAM Triad (MB/s)'),
    ('fio_seq', 'write_mib_s', 'fio buffered sequential write (MiB/s)'),
    ('fio_seq', 'read_mib_s', 'fio buffered verification read (MiB/s)'),
    ('fio_random', 'write_iops', 'fio 4 KiB random write (IOPS)'),
    ('fio_random', 'read_iops', 'fio 4 KiB verification read (IOPS)'),
    ('fio_direct', 'write_mib_s', 'fio direct-requested sequential write (MiB/s)'),
    ('fio_direct', 'read_mib_s', 'fio direct-requested verification read (MiB/s)'),
    ('posix_seq', 'write_mib_s', 'POSIX buffered write (MiB/s)'),
    ('posix_seq', 'read_verify_mib_s', 'POSIX warm verified read (MiB/s)'),
    ('posix_seq', 'warm_read_ms', 'POSIX 64 MiB warm read + verify (ms)'),
    ('posix_seq', 'advised_read_ms', 'POSIX 64 MiB read + verify after DONTNEED (ms)'),
    ('posix_seq', 'fdatasync_ms', 'POSIX fdatasync (ms)'),
]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('capture', type=Path)
    parser.add_argument('--platforms', nargs='+')
    args = parser.parse_args()
    records = [json.loads(s) for s in args.capture.read_text().splitlines()]
    metadata = next(r for r in records if r['kind'] == 'metadata')
    platforms = args.platforms or metadata['platforms']
    samples = defaultdict(list)
    for r in records:
        if r['kind'] == 'sample':
            samples[r['platform'], r['workload']].append(r)
    print('| Guest workload | ' + ' | '.join(platforms) + ' |')
    print('|---|' + '---:|' * len(platforms))
    for workload, metric, desc in ROWS:
        cells = []
        for provider in platforms:
            rs = samples[provider, workload]
            if any('error' in r for r in rs) or {r['run'] for r in rs} != set(range(1, metadata['runs']+1)) or len(rs) != metadata['runs']:
                cells.append('incomplete')
                continue
            align = samples[provider, 'direct_probe']
            if workload == 'fio_direct' and (len(align) != metadata['runs'] or any(r.get('metrics', {}).get('unaligned_errno') != 22 or r['metrics']['aligned'] != 4096 for r in align)):
                cells.append('alignment unverified')
                continue
            values = [r['metrics'][metric] for r in rs]
            cells.append(f'{median(values):.3f} [{min(values):.3f}–{max(values):.3f}]')
        print('| ' + ' | '.join([desc, *cells]) + ' |')


if __name__ == '__main__':
    main()
