"""Offline simulation with real deployment resolution and R2DEF encoding, no IPC or robot."""
from __future__ import annotations

import argparse
from contextlib import ExitStack
from pathlib import Path
import secrets
import tempfile
import time

from r2kernel.interface import PreparedSchemaContext
from r2kernel.manifest import load_deployment_manifest
from r2kernel.platform import Grant, Observation, Outcome, PlatformClient, PlatformExecutor
from r2kernel.spec_paths import spec_root_candidates

if __package__:
    from .transfer import MODE, TRANSFER, transfer_order
else:
    from transfer import MODE, TRANSFER, transfer_order

ROOT = Path(__file__).resolve().parent


class Cell:
    """One workpiece in a two-station simulator. The provider reports actual station observations."""

    def __init__(self):
        self.stations = {'A': 'part-7', 'B': ''}
        self.mode = 'automatic'
        self.revision = 0
        self.dispatches = 0

    def observe(self, action, instance):
        if action == MODE:
            value = {'mode': self.mode}
        else:
            station = instance or 'A'
            value = {'station': station, 'material_id': self.stations[station]}
        return Observation(value, time.time_ns(), self.revision)

    def start(self, action, task_id, payload):
        src, dst, item = payload['source'], payload['destination'], payload['material_id']
        if (not item or src == dst or self.mode != 'automatic'
                or self.stations.get(src) != item or self.stations.get(dst) != ''):
            return Outcome('failed', error='precondition_failed')
        self.dispatches += 1
        self.phases = iter(self.cycle(src, dst))
        return self.inspect(action, task_id, payload)

    def inspect(self, action, task_id, payload):
        phase = next(self.phases, None)
        if phase:
            self.revision += 1
            return Outcome('running', progress={'phase': phase})
        return self.reconcile(action, task_id, payload)

    def cancel(self, action, task_id, payload):
        if self.stations[payload['source']] == payload['material_id']:
            self.phases = iter(())
            return Outcome('canceled', result={'material_id': payload['material_id'], 'location': payload['source']})
        # An in-flight transfer completes at the next station before a stop can be confirmed.
        return self.inspect(action, task_id, payload)

    def reconcile(self, action, task_id, payload):
        if action == MODE:
            return Outcome('succeeded' if self.mode == payload['mode'] else 'reconciliation_required')
        dst = payload['destination']
        if not self.stations[payload['source']] and self.stations[dst] == payload['material_id']:
            return Outcome('succeeded', result={'material_id': self.stations[dst], 'location': dst})
        return Outcome('reconciliation_required')

    def set_state(self, action, task_id, payload):
        if payload['mode'] not in ('automatic', 'manual'):
            return Outcome('failed', error='invalid_mode')
        self.mode = payload['mode']
        self.revision += 1
        return self.reconcile(action, task_id, payload)


class ArmCell(Cell):
    def cycle(self, src, dst):
        yield 'approach'
        held = self.stations[src]
        self.stations[src] = ''
        yield 'grasp'
        self.stations[dst] = held
        yield 'release'


class ConveyorCell(Cell):
    def cycle(self, src, dst):
        yield 'plc_start'
        self.stations[dst], self.stations[src] = self.stations[src], ''
        yield 'photoeye'


class LocalComponent:
    def __init__(self, manifest):
        self.subsystem_manifest = manifest
        self.handlers = {}

    def register_typed_procedure(self, name, handler, *, request_type, response_type):
        self.handlers[name] = (handler, request_type, response_type)


class LocalCellTransport:
    """Stand in for Control and carry the actual request and reply over the declared binding."""

    def __init__(self, deployment, provider):
        self.deployment = deployment
        self.subsystem_manifest = deployment.subsystems['app.production']
        self.provider = provider
        self.context = PreparedSchemaContext(spec_root_candidates())

    now_ns = staticmethod(time.time_ns)

    def call_bound_procedure(self, *, binding, procedure, request_type, response_type, params, timeout_ms):
        route = self.deployment.resolve('app.production', binding)
        if route.contract != 'api.platform.v1' or route.provider_interface != 'platform_executor':
            raise RuntimeError('Invalid platform binding')
        handler, req, rep = self.provider.handlers[procedure]
        if (req, rep) != (request_type, response_type):
            raise RuntimeError('Procedure contract mismatch')
        request_codec, reply_codec = self.context.prepare(req), self.context.prepare(rep)
        result = handler(request_codec.decode(request_codec.encode(params)))
        return dict(ok=True, result=reply_codec.decode(reply_codec.encode(result)))


def run(device, register=None):
    deployment = load_deployment_manifest(ROOT / f'{device}-deployment.yaml')
    route = deployment.resolve('app.production', 'platform')
    component = deployment.subsystems[route.target_subsystem]
    catalog = component.platform_catalog
    provider_id = catalog[TRANSFER]['provider']
    cell = {'arm': ArmCell, 'conveyor': ConveyorCell}[provider_id]()
    operator = Grant('production', secrets.token_bytes(32), frozenset(catalog),
                     frozenset(group for item in catalog.values() for group in item['resources']))

    with tempfile.TemporaryDirectory() as temporary:
        root = Path(temporary)
        with PlatformExecutor(ROOT / f'{provider_id}-catalog.yaml', {provider_id: cell},
                              root / 'platform.db', platform_id='cell', grants={'app': operator}) as executor, ExitStack() as stack:
            if register:
                transport = stack.enter_context(register(deployment, executor, root))
            else:
                provider = LocalComponent(component)
                executor.register(provider)
                transport = LocalCellTransport(deployment, provider)
            client = PlatformClient.from_subsystem(transport, 'platform', platform_id='cell',
                                                   key_id='app', secret=operator.secret)
            print(f'app.production → compound.cell.platform → {route.target_subsystem}')
            task = transfer_order(client, executor.tick)
            if cell.dispatches != 1:
                raise RuntimeError(f'Expected a single transfer, saw {cell.dispatches}')
            print(f'  dispatches={cell.dispatches}')
            return task


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--device', choices=('arm', 'conveyor', 'both'), default='both')
    arg = parser.parse_args()
    for name in (('arm', 'conveyor') if arg.device == 'both' else (arg.device,)):
        run(name)
