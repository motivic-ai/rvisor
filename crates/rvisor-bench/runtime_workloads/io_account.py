"""Read cgroup v2 block-device counters and Linux per-process storage accounting."""
import glob
import json
from pathlib import Path
import subprocess
import sys
import time


def counters(path):
    values = {}
    for line in path.read_text().splitlines():
        device, *fields = line.split()
        values[device] = {k:int(n) for k, n in (f.split('=') for f in fields)}
    return values


def observe(patterns):
    result = {}
    for pattern in patterns:
        populated = []
        for name in glob.glob(pattern):
            path = Path(name).resolve()
            if not path.is_relative_to('/sys/fs/cgroup'):
                raise ValueError('expected a cgroup v2 directory')
            if 'populated 1' in (path/'cgroup.events').read_text().splitlines():
                populated.append(path)
        if len(populated) != 1:
            raise ValueError(f'expected exactly one active cgroup for {pattern}, got {len(populated)}')
        path, = populated
        # A delegated subtree may omit the io controller. Keep the unavailable
        # reading distinct from zero I/O and retain the per-process fallback.
        procs = {}
        for pid in (path/'cgroup.procs').read_text().split():
            try:
                fields = dict(line.split(': ') for line in Path('/proc',pid,'io').read_text().splitlines())
                procs[pid] = {k:int(fields[k]) for k in ('read_bytes','write_bytes','cancelled_write_bytes')}
            except (FileNotFoundError, ProcessLookupError):
                pass
        result[str(path)] = {'io_stat': counters(path/'io.stat') if (path/'io.stat').exists() else None, 'proc_io': procs}
    return result


def current():
    v2 = next(line[3:] for line in Path('/proc/self/cgroup').read_text().splitlines() if line.startswith('0::'))
    return ['/sys/fs/cgroup' + v2]


def main():
    if sys.argv[1] == 'sample':
        print(json.dumps(observe(json.loads(sys.argv[2])))); return
    scopes = current()
    pre = observe(scopes)
    proc = subprocess.run(sys.argv[2:], text=True, capture_output=True)
    post = observe(scopes)
    time.sleep(1)
    print(json.dumps({'exit_code':proc.returncode, 'stdout':proc.stdout, 'stderr':proc.stderr,
                      'block_io':{'before':pre, 'return':post, 'settle':observe(scopes)}}))


if __name__ == '__main__':
    main()
