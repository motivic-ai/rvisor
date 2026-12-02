"""Compare identical optimized workload binaries through local SDKs, Linux, and runsc."""
import argparse
import base64
from contextlib import ExitStack
import hashlib
import io
import json
import os
from pathlib import Path
import re
import shlex
import subprocess
import tarfile
import time
import uuid

HERE = Path(__file__).resolve().parent
GUEST_PYTHON = '/usr/local/bin/python3'


def workloads():
    jobs = {'direct_probe': ['io-check', 'probe', 'alignment.test'],
            '7zip': ['7zzs', 'b', '1', '-mmt1', '-md22'], 'stream': ['stream'],
            'posix_seq': ['io-check', 'verify', 'posix.test']}
    for name, rw, bs, size, direct in [('fio_seq', 'write', '128k', '64m', 0),
                                      ('fio_random', 'randwrite', '4k', '16m', 0),
                                      ('fio_direct', 'write', '128k', '64m', 1)]:
        jobs[name] = ['fio', '--name=' + name, '--filename=' + name + '.test', '--rw=' + rw,
                      '--bs=' + bs, '--size=' + size, '--direct=' + str(direct), '--ioengine=psync',
                      '--iodepth=1', '--numjobs=1', '--thread', '--fallocate=none', '--invalidate=0',
                      '--end_fsync=1', '--verify=crc32c', '--verify_fatal=1', '--unlink=1',
                      '--group_reporting', '--eta=never', '--output-format=json']
        if name == 'fio_random':
            jobs[name].append('--fdatasync=64')
    jobs['fio_stock'] = ['fio-stock', *[a.replace('64m', '4m').replace('fio_seq', 'fio_stock') for a in jobs['fio_seq'][1:]]]
    return jobs


def metrics(name, output):
    if name == '7zip':
        row = re.search(r'^Avr:\s+([\d ]+)\s*\|\s*([\d ]+)$', output, re.M)
        if row is None or 'Tot:' not in output:
            raise ValueError('incomplete 7-Zip ratings')
        c, d = ([int(v) for v in g.split()] for g in row.groups())
        return {'compress_mips': c[3], 'decompress_mips': d[3],
                'compress_kib_s': c[0], 'decompress_kib_s': d[0]}
    if name == 'stream':
        if 'Solution Validates:' not in output:
            raise ValueError('STREAM array verification failed')
        rows = dict(re.findall(r'^(Copy|Scale|Add|Triad):\s+([\d.]+)', output, re.M))
        if len(rows) != 4:
            raise ValueError('incomplete STREAM results')
        return {k.lower() + '_mb_s': float(v) for k, v in rows.items()}
    if name.startswith('fio_'):
        # Warnings preceding fio's JSON are retained with the raw output.
        r = json.loads(output[output.index('{'):]); j, = r['jobs']
        n = {'fio_random': 16, 'fio_stock': 4}.get(name, 64) * 2**20
        if j['error'] or any(j[op]['io_bytes'] != n for op in ('read', 'write')):
            raise ValueError('fio reported an error or incomplete verified byte counts')
        return {op + '_' + metric: j[op][key] / divisor for op in ('write', 'read')
                for metric, key, divisor in [('mib_s', 'bw_bytes', 2**20), ('iops', 'iops', 1)]}
    m = json.loads(output)
    if name == 'posix_seq' and m['bytes'] != 64 * 2**20:
        raise ValueError('incomplete POSIX readback')
    return m


class Guest:
    def __init__(self, args, platform):
        self.rvisor = platform == 'rvisor'
        self.timeout = args.timeout
        self.work = '/root/runtime-workloads-' + uuid.uuid4().hex
        if self.rvisor:
            from rvisor import Client, Sandbox
            self.box = Sandbox.create(client=Client(os.environ['RVISOR_API_URL']), image=args.rvisor_image,
                tty=False, argv=['/bin/sleep', '3600'], cpu_millis=1000, memory_mib=args.memory, wait_ready=True)
        else:
            import modal
            self.box = modal.Sandbox.create('/bin/sleep', '3600', app=modal.App.lookup(args.modal_app),
                image=modal.Image.from_registry(args.modal_image), cpu=(1, 1), memory=(args.memory, args.memory), timeout=3600)

    def command(self, argv, cwd):
        result = self.box.exec(*argv, workdir=cwd, timeout=self.timeout)
        if self.rvisor:
            return dict(exit_code=result.exit_code, stdout=result.stdout, stderr=result.stderr)
        return dict(stdout=result.stdout.read(), stderr=result.stderr.read(), exit_code=result.wait())

    def bootstrap(self, packed):
        def checked(argv, cwd='/'):
            result = self.command(argv, cwd)
            if result['exit_code']:
                raise ValueError(f"guest setup exit {result['exit_code']}: {result['stderr'][:600]}")
        checked(['/bin/mkdir', self.work])
        encoded = base64.b64encode(packed).decode()
        chunks = [encoded[i:i+48000] for i in range(0, len(encoded), 48000)]
        batch = 6 if self.rvisor else 1
        for i in range(0, len(chunks), batch):
            checked([GUEST_PYTHON, '-c', "import base64,sys;open('payload','ab').write(base64.b64decode(''.join(sys.argv[1:])))", *chunks[i:i+batch]], self.work)
        checked([GUEST_PYTHON, '-c', "import hashlib,tarfile,pathlib,sys;p=pathlib.Path('payload');assert hashlib.sha256(p.read_bytes()).hexdigest()==sys.argv[1];t=tarfile.open(p);t.extractall(filter='data');p.unlink()", hashlib.sha256(packed).hexdigest()], self.work)

    def run(self, argv):
        return self.command([self.work + '/' + argv[0], *argv[1:]], self.work)

    def close(self):
        if self.rvisor:
            self.box.terminate(grace_ms=0)
            self.box.wait(timeout=20, poll_interval=.05)
        else:
            self.box.terminate(wait=True)


def host_call(args, platform, argv):
    bits = ['python3', '-c', (HERE / 'host.py').read_text()]
    if platform == 'runsc' or args.io_scopes:
        bits = ['sudo', '-n', *bits]
    cmd = ['ssh', '-T', '--', args.host, shlex.join(bits)] if args.host else bits
    config = dict(root=args.host_root, platform=platform, argv=argv, timeout=args.timeout, memory=args.memory)
    if args.io_scopes:
        config['io_monitor'] = (HERE / 'io_account.py').read_text()
    response = subprocess.run(cmd, input=json.dumps(config), text=True, capture_output=True, timeout=args.timeout+20)
    if response.returncode:
        raise ValueError(response.stderr[-800:])
    return json.loads(response.stdout)


def observe_scopes(args, provider):
    scopes = json.loads(args.io_scopes.read_text())[provider]
    cmd = ['sudo', '-n', 'python3', '-c', (HERE / 'io_account.py').read_text(), 'sample', json.dumps(scopes)]
    if args.host:
        cmd = ['ssh', '-T', '--', args.host, shlex.join(cmd)]
    return json.loads(subprocess.check_output(cmd, text=True, timeout=10))


def check_host_tools(args, packed):
    names = ['7zzs', 'stream', 'fio', 'fio-stock', 'io-check']
    with tarfile.open(fileobj=io.BytesIO(packed)) as archive:
        if set(archive.getnames()) != set(names):
            raise ValueError('bundle must contain exactly the expected workload binaries')
        expected = {name: hashlib.sha256(archive.extractfile(name).read()).hexdigest() for name in names}
    cmd = ['sha256sum', *[str(Path(args.host_root) / 'tools' / name) for name in names]]
    if args.host:
        cmd = ['ssh', '-T', '--', args.host, shlex.join(cmd)]
    lines = subprocess.check_output(cmd, text=True).splitlines()
    actual = {Path(line.split(maxsplit=1)[1]).name: line.split(maxsplit=1)[0] for line in lines}
    if actual != expected:
        raise ValueError('Linux staged binaries differ from SDK bundle')
    return expected


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument('--host', help='SSH target for Linux and runsc (default local Linux)')
    p.add_argument('--host-root', required=True, help='pre-staged tools/ and runtime/runsc on Linux')
    p.add_argument('--bundle', type=Path, required=True)
    p.add_argument('--out', type=Path, required=True)
    p.add_argument('--runs', type=int, default=5)
    p.add_argument('--io-scopes', type=Path, help='optional SDK worker cgroup globs for an independent I/O accounting pass')
    p.add_argument('--memory', type=int, default=2048)
    p.add_argument('--timeout', type=int, default=60)
    p.add_argument('--rvisor-image', default='ubuntu')
    p.add_argument('--modal-image', default='python:3.12-slim')
    p.add_argument('--modal-app')
    p.add_argument('--platforms', nargs='+', choices=['native','runsc','rvisor','modal'], default=['native','runsc','rvisor'])
    p.add_argument('--only', nargs='+', choices=workloads())
    args = p.parse_args()
    if args.runs < 1 or args.timeout < 1 or len(set(args.platforms)) != len(args.platforms):
        p.error('use positive runs/timeout and unique platforms')
    jobs = workloads()
    packed = args.bundle.read_bytes()
    hashes = check_host_tools(args, packed)
    with args.out.open('x') as out, ExitStack() as cleanup:
        def emit(record):
            print(json.dumps(record), file=out, flush=True)
        emit(dict(kind='metadata', bundle_sha256=hashlib.sha256(packed).hexdigest(), memory_mib=args.memory,
                  platforms=args.platforms, runs=args.runs, binary_sha256=hashes, commands=jobs))
        guests = {}
        for name in args.platforms:
            if name in ('rvisor', 'modal'):
                box = Guest(args, name)
                cleanup.callback(box.close)
                box.bootstrap(packed)
                limits = box.command([GUEST_PYTHON, '-c', "from pathlib import Path;import json;root=Path('/sys/fs/cgroup');print(json.dumps({n:(root/n).read_text().strip() if (root/n).exists() else None for n in ('cpu.max','memory.max')}))"], box.work)
                emit(dict(kind='guest', platform=name, exposed_cgroup=limits))
                guests[name] = box
        for i in range(args.runs):
            order = args.platforms[i % len(args.platforms):] + args.platforms[:i % len(args.platforms)]
            for name in args.only or jobs:
                for platform in order:
                    row = dict(kind='sample', run=i+1, platform=platform, workload=name)
                    start = time.monotonic()
                    try:
                        if platform in guests:
                            prior = observe_scopes(args, platform) if args.io_scopes else None
                            response = guests[platform].run(jobs[name])
                            if prior is not None:
                                after = observe_scopes(args, platform)
                                time.sleep(1)
                                response['block_io'] = {'before':prior, 'return':after, 'settle':observe_scopes(args, platform)}
                        else:
                            response = host_call(args, platform, jobs[name])
                        row.update(response)
                        if response['exit_code']:
                            raise ValueError('workload exit ' + str(response['exit_code']))
                        row['metrics'] = metrics(name, response['stdout'])
                    except Exception as e:
                        row['error'] = str(e)
                    row['wall_s'] = time.monotonic()-start
                    emit(row)
                    print(i+1, platform, name, row.get('metrics', row.get('error')), flush=True)


if __name__ == '__main__':
    main()
