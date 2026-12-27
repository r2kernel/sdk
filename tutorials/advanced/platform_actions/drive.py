"""Measure signed reference and observation round trips on a simulated, expiring drive."""
from __future__ import annotations

import argparse
import math
from pathlib import Path
import secrets
from statistics import median
import tempfile
import time

from r2kernel.manifest import load_deployment_manifest
from r2kernel.platform import Grant, Observation, PlatformClient, PlatformExecutor

from demo import ROOT
from run_control import registered


DRIVE = 'action.mobility.drive_reference.v1'
ZERO = {'x': 0.0, 'y': 0.0, 'z': 0.0}


class Drive:
    """The simulator applies a reference only until its deadline, even without a client."""

    def __init__(self):
        self.deadline = 0
        self.sequence = 0
        self.reference = None

    def observe(self, action, instance):
        now = time.time_ns()
        active = now < self.deadline
        twist = self.reference if active else dict(linear=ZERO, angular=ZERO)
        state = dict(mode=dict(value='active' if active else 'hold'), drive_enabled=active,
                     fault_active=False, applied_twist=twist)
        return Observation(state, now, self.sequence)

    def update_session(self, action, session_id, payload, sequence, expires_ns):
        self.reference = payload['twist']
        self.sequence = sequence
        self.deadline = expires_ns

    def expire_session(self, action, session_id):
        self.deadline = 0


def run(binary, count, hz, ttl_ms):
    deployment = load_deployment_manifest(ROOT / 'mobile-deployment.yaml')
    grant = Grant('driver', secrets.token_bytes(32), frozenset({DRIVE}), frozenset({'base_drive'}))
    samples = {'update_session': [], 'read_observations': []}
    drive = Drive()
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        with PlatformExecutor(ROOT / 'mobile-catalog.yaml', {'drive': drive}, root / 'platform.db',
                              platform_id='mobile', grants={'driver': grant}) as executor, \
                registered(binary, deployment, executor, root) as app:
            client = PlatformClient.from_subsystem(app, 'platform', platform_id='mobile',
                                                   key_id='driver', secret=grant.secret)
            lease = client.open_session(DRIVE, request_key='test-drive', ttl_ms=ttl_ms)
            sid = lease['session_id']
            reference = dict(twist=dict(linear=dict(ZERO, x=0.25), angular=ZERO))
            start = time.perf_counter()
            overruns = 0
            for sequence in range(1, count + 1):
                before = time.perf_counter()
                client.update_session(sid, reference, sequence=sequence)
                middle = time.perf_counter()
                state = client.read_observations(DRIVE)
                after = time.perf_counter()
                if state['payload']['applied_twist']['linear']['x'] != 0.25 or state['revision'] != sequence:
                    raise RuntimeError('Drive did not observe the latest sequence')
                samples['update_session'].append((middle - before) * 1000)
                samples['read_observations'].append((after - middle) * 1000)
                delay = start + sequence / hz - after
                overruns += int(delay < 0)
                time.sleep(max(0, delay))
            time.sleep(ttl_ms / 1000)
            if drive.observe(DRIVE, '').payload['drive_enabled']:
                raise RuntimeError('Device retained an expired reference')
            executor.tick()
            if client.get_session(sid)['state'] != 'expired':
                raise RuntimeError('Lease survived expiry')
            print(f'{count} cycles, requested {hz:g} Hz, {overruns} overruns, lease expired')
            for method, values in samples.items():
                p95 = sorted(values)[math.ceil(count * 0.95) - 1]
                print(f'{method}: median={median(values):.3f} ms p95={p95:.3f} ms')


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--binary', type=Path, required=True)
    parser.add_argument('--count', type=int, default=100)
    parser.add_argument('--hz', type=float, default=20)
    parser.add_argument('--ttl-ms', type=int, default=500)
    args = parser.parse_args()
    if args.count < 1 or not math.isfinite(args.hz) or args.hz <= 0 or 1000 / args.hz >= args.ttl_ms:
        parser.error('Set a positive count and a period shorter than the lease')
    run(args.binary, args.count, args.hz, args.ttl_ms)
