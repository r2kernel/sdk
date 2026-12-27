"""A private, loopback-only development Control on Linux, for examples that need real bindings."""
from __future__ import annotations

from contextlib import contextmanager
import grp
import os
import secrets
import socket
import subprocess
import time
from unittest.mock import patch

import yaml
from r2kernel.core.control_client import exchange_control_request


def port(kind=socket.SOCK_STREAM):
    with socket.socket(socket.AF_INET, kind) as sock:
        sock.bind(('127.0.0.1', 0))
        return sock.getsockname()[1]


@contextmanager
def manager(binary, root):
    path = root / 'control.sock'
    config = {
        'contracts': {'policy': 'strict'},
        'core_scheduling': {'policy': 'other', 'priority': 0},
        'control': {'socket_path': str(path), 'api_host': '127.0.0.1', 'advertise_host': '127.0.0.1',
                    'api_port': port(), 'ui_port': 0, 'ws_port': 0, 'udp_port': port(socket.SOCK_DGRAM),
                    'frontend': {'mode': 'disabled'}},
        'federation': {'bind_host': '127.0.0.1', 'bind_port': 0, 'peers': []},
        'control_transport': {'relay_enabled': False, 'rt_memory_lock_enabled': False,
                              'shared_buffer_pool_name': 'cell-' + secrets.token_hex(8)},
        'resource_service': {'mode': 'disabled'},
        'time_sync': {'enabled': False, 'management_mode': 'external'},
        'shm_manager': {'topic_buffer_pool_name': 'cell-' + secrets.token_hex(8), 'topic_buffer_slot_count': 32768},
        'packages': {'install_dir': str(root / 'packages')},
    }
    config_path = root / 'config.yaml'
    config_path.write_text(yaml.safe_dump(config))
    with patch.dict(os.environ, RUNTIME_DIRECTORY=str(root),
                    R2KERNEL_RUNTIME_IPC_GROUP=grp.getgrgid(os.getgid()).gr_name,
                    R2KERNEL_CONTROL_SOCKET=str(path), R2KERNEL_RESOURCE_SERVICE_MODE='disabled'):
        with subprocess.Popen([binary.resolve(), '--config', config_path], cwd=root) as process:
            try:
                deadline = time.monotonic() + 10
                while not path.is_socket():
                    if process.poll() is not None or time.monotonic() >= deadline:
                        raise RuntimeError('Failed to start private Control')
                    time.sleep(0.05)
                yield
            finally:
                if process.poll() is None:
                    process.terminate()
                    try:
                        process.wait(timeout=5)
                    except subprocess.TimeoutExpired:
                        process.kill()


def bind(deployment, timeout_s=10.0):
    """Bind like `r2kernel deploy up`: a program can report Ready up to a heartbeat before Control knows it."""
    deadline = time.monotonic() + timeout_s

    # Resolve the Compound's provider before accepting a binding to its export.
    def through_export(pair):
        target = pair[1]
        return target.interface in deployment.subsystems[target.subsystem].exports

    for source, target in sorted(deployment.bindings.items(), key=through_export):
        request = {'cmd': 'binding_set', 'source': source.format(), 'target': target.format()}
        while not (result := exchange_control_request(request)).get('ok'):
            waiting = (result.get('binding') or {}).get('state') == 'codec_context_unavailable'
            if not waiting or time.monotonic() >= deadline:
                raise RuntimeError(result)
            time.sleep(0.05)
