"""Run the cell demo through a private, loopback-only development Control on Linux."""
from __future__ import annotations

import argparse
from contextlib import ExitStack, contextmanager
from pathlib import Path
import sys

from r2kernel import AppSubsystem, ComponentSubsystem, CompoundSubsystem
from r2kernel.datatype.common import DeviceState

from demo import run

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / 'lib'))
from private_control import bind, manager  # noqa: E402


class Lifecycle:
    executor = None

    def on_initialize(self):
        if self.executor:
            self.executor.register(self)
        return True

    def on_start(self):
        if self.executor:
            self.start_procedure_server()
        return True

    def on_terminate(self):
        if self.executor:
            self.stop_procedure_server()
        return True

    def on_reset(self):
        return self.on_terminate()


class Component(Lifecycle, ComponentSubsystem):
    pass


class Compound(Lifecycle, CompoundSubsystem):
    pass


class App(Lifecycle, AppSubsystem):
    pass


def start_node(cleanup, cls, name, deployment, executor, root):
    node = cls(name=name, user_data_path=str(root / name), log_level='WARNING',
               manifest_path=deployment.subsystems[name].path, deployment_manifest_path=deployment.path)
    if cls is Component:
        node.executor = executor
    cleanup.callback(node.terminate)
    node.initialize()
    if node.state != DeviceState.READY:
        raise RuntimeError(f'{name} did not initialize: {node.state}')
    node.start()
    if node.state != DeviceState.OPERATING:
        raise RuntimeError(f'{name} did not start: {node.state}')
    return node


@contextmanager
def registered(binary, deployment, executor, root):
    with manager(binary, root), ExitStack() as cleanup:
        route = deployment.resolve('app.production', 'platform')
        for cls, name in ((Component, route.target_subsystem), (Compound, 'compound.cell'), (App, 'app.production')):
            node = start_node(cleanup, cls, name, deployment, executor, root)
        bind(deployment)
        if node.binding_target('platform') != route.target_subsystem:
            raise RuntimeError('Control did not resolve the declared provider')
        yield node


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--binary', type=Path, required=True)
    parser.add_argument('--device', choices=('arm', 'conveyor', 'both'), default='both')
    args = parser.parse_args()
    for name in (('arm', 'conveyor') if args.device == 'both' else (args.device,)):
        run(name, register=lambda *values: registered(args.binary, *values))
