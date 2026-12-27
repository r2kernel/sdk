"""Exercise the C++ App against Python providers with a private Linux Control."""
from __future__ import annotations

import argparse
from contextlib import ExitStack
import hmac
from pathlib import Path
import secrets
import subprocess
import sys
import tempfile

from r2kernel.manifest import load_deployment_manifest
from r2kernel.platform import Grant, Limits, PlatformExecutor

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from demo import ArmCell, ConveyorCell, ROOT  # noqa: E402
from run_control import Component, Compound, bind, manager, start_node  # noqa: E402


def run(device, binary, client, timeout):
    deployment = load_deployment_manifest(ROOT / f'{device}-deployment.yaml')
    target = deployment.resolve('app.production', 'platform').target_subsystem
    catalog = deployment.subsystems[target].platform_catalog
    provider = {'arm': ArmCell, 'conveyor': ConveyorCell}[device]()
    resources = frozenset(name for item in catalog.values() for name in item['resources'])
    operator = Grant('production', secrets.token_bytes(32), frozenset(catalog), resources)
    with tempfile.TemporaryDirectory(prefix='p') as directory, ExitStack() as cleanup:
        root = Path(directory)
        cleanup.enter_context(manager(binary, root))
        executor = cleanup.enter_context(PlatformExecutor(
            ROOT / f'{device}-catalog.yaml', {device: provider}, root / 'platform.db',
            platform_id='cell', grants={'app': operator}, limits=Limits(page_size=1),
        ))
        start_node(cleanup, Component, target, deployment, executor, root)
        start_node(cleanup, Compound, 'compound.cell', deployment, executor, root)
        command = ['timeout', '--kill-after=5', str(timeout), client.resolve(), root / 'app.production',
                   deployment.subsystems['app.production'].path, deployment.path]
        with subprocess.Popen(command, cwd=root, stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True) as app:
            for line in app.stdout:
                if not line.startswith('fixture '):
                    print(line, end='')
                    continue
                _, operation, *args = line.split()
                response = 'ok'
                if operation == 'sign':
                    response = hmac.digest(operator.secret, bytes.fromhex(args[0]), 'sha256').hex()
                elif operation == 'nonce':
                    response = secrets.token_hex(16)
                elif operation == 'bind':
                    bind(deployment)
                elif operation == 'tick':
                    executor.tick()
                else:
                    raise RuntimeError('Unexpected fixture operation')
                app.stdin.write(response + '\n')
                app.stdin.flush()
            if app.wait() != 0:
                raise RuntimeError(f'C++ fixture exited with status {app.returncode}')
        if provider.dispatches != 1 or provider.stations != {'A': '', 'B': 'part-7'}:
            raise RuntimeError('Expected one confirmed physical transition in the simulation')
        print(f'C++ App → compound.cell → {target} passed with one dispatch')


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--binary', type=Path, required=True, help='Path to r2kernel-control')
    parser.add_argument('--client', type=Path, required=True, help='Path to platform_task_fixture')
    parser.add_argument('--device', choices=('arm', 'conveyor', 'both'), default='both')
    parser.add_argument('--timeout', type=int, default=30, help='Per-App timeout in seconds')
    args = parser.parse_args()
    if args.timeout <= 0:
        parser.error('--timeout must be positive')
    for name in (('arm', 'conveyor') if args.device == 'both' else (args.device,)):
        run(name, args.binary, args.client, args.timeout)
