"""Execute one native or runsc sample in a unique directory on the Linux measurement host."""
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import uuid


def execute(config):
    root = Path(config['root']).resolve()
    tools = root / 'tools'
    argv = config['argv']
    with tempfile.TemporaryDirectory(prefix='sample-', dir=root) as d:
        work = Path(d)
        if config['platform'] == 'native':
            cmd = [str(tools / argv[0]), *argv[1:]]
        else:
            bundle = work / 'bundle'
            rootfs = bundle / 'rootfs'
            for folder in ['work', 'tools', 'proc', 'dev']:
                (rootfs / folder).mkdir(parents=True)
            data = work / 'data'
            data.mkdir()
            mounts = [{'destination': '/proc', 'type': 'proc', 'source': 'proc'},
                      {'destination': '/dev', 'type': 'tmpfs', 'source': 'tmpfs'},
                      {'destination': '/tools', 'type': 'bind', 'source': str(tools), 'options': ['rbind', 'ro']},
                      {'destination': '/work', 'type': 'bind', 'source': str(data), 'options': ['rbind', 'rw']}]
            spec = {'ociVersion': '1.0.2', 'root': {'path': 'rootfs'}, 'process': {'user': {'uid': 0, 'gid': 0},
                    'terminal': False, 'cwd': '/work', 'args': ['/tools/' + argv[0], *argv[1:]],
                    'env': ['LC_ALL=C', 'PATH=/tools'], 'noNewPrivileges': True}, 'mounts': mounts,
                    'linux': {'namespaces': [{'type': n} for n in ('pid', 'ipc', 'uts', 'mount', 'network')]}}
            (bundle / 'config.json').write_text(json.dumps(spec))
            cmd = ['unshare', '--mount', '--propagation', 'private', '--', str(root / 'runtime/runsc'), '--root=' + str(work / 'state'), '--platform=systrap',
                   '--ignore-cgroups', '--network=none', '--overlay2=none', 'run', '--bundle', str(bundle), 'bench-' + uuid.uuid4().hex]
        unit = 'runtime-workload-' + uuid.uuid4().hex + '.scope'
        scope = ['systemd-run', '--scope', '--quiet', '--unit=' + unit, '-p', 'CPUQuota=100%', '-p', f'MemoryMax={config["memory"]}M']
        if config.get('io_monitor'):
            scope += ['-p', 'IOAccounting=yes']
            cmd = ['python3', '-c', config['io_monitor'], 'exec', *cmd]
        if os.geteuid() != 0:
            scope.append('--user')
        try:
            proc = subprocess.run([*scope, '--', *cmd], cwd=work, text=True, errors='replace', capture_output=True, timeout=config['timeout'])
            if config.get('io_monitor') and proc.returncode == 0:
                return json.loads(proc.stdout)
            return {'exit_code': proc.returncode, 'stdout': proc.stdout, 'stderr': proc.stderr}
        except subprocess.TimeoutExpired as err:
            systemctl = ['systemctl'] if os.geteuid() == 0 else ['systemctl', '--user']
            subprocess.run([*systemctl, 'stop', unit], check=True, timeout=20)
            return {'exit_code': 124, 'stdout': '', 'stderr': f'host command exceeded {err.timeout}s'}


if __name__ == '__main__':
    print(json.dumps(execute(json.load(sys.stdin))))
