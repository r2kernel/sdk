"""Native platform wire and local executor, with a deterministic clock and simulated device."""
from __future__ import annotations

from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
import sqlite3
import tempfile
import time
import unittest
from unittest import mock

import yaml

from r2kernel.platform import Grant, Limits, Observation, Outcome, PlatformClient, PlatformError, PlatformExecutor


TASK = 'action.material.transfer.v1'
MODE = 'action.cell.mode.v1'
DRIVE = 'action.mobility.drive_reference.v1'
ORDER = {'material_id': 'part-1', 'source': 'A', 'destination': 'B'}
VECTOR = {'x': 0.0, 'y': 0.0, 'z': 0.0}
REFERENCE = {'twist': {'linear': dict(VECTOR, x=0.1), 'angular': VECTOR}}
ACTIONS = frozenset({TASK, MODE, DRIVE})


class Device:
    def __init__(self, clock):
        self.clock = clock
        self.starts = []
        self.location = 'A'
        self.mode = 'automatic'
        self.references = []
        self.expired = []

    def start(self, action, task_id, payload):
        self.starts.append(task_id)
        return Outcome('running', progress={'phase': 'pick'})

    def inspect(self, action, task_id, payload):
        self.location = 'B'
        return self.reconcile(action, task_id, payload)

    def cancel(self, action, task_id, payload):
        if self.location == 'A':
            return Outcome('canceled')
        return self.reconcile(action, task_id, payload)

    def reconcile(self, action, task_id, payload):
        if action == MODE:
            return Outcome('succeeded' if self.mode == payload['mode'] else 'reconciliation_required')
        if self.location != payload['destination']:
            return Outcome('reconciliation_required')
        return Outcome('succeeded', result={'location': self.location, 'material_id': payload['material_id']})

    def observe(self, action, instance):
        return Observation({'mode': self.mode}, self.clock(), 7)

    def set_state(self, action, task_id, payload):
        if payload['mode'] not in ('manual', 'automatic'):
            return Outcome('failed', error='invalid_mode')
        self.mode = payload['mode']
        return Outcome('succeeded')

    def update_session(self, action, session_id, payload, sequence, deadline):
        self.references.append((session_id, sequence, deadline))

    def expire_session(self, action, session_id):
        self.expired.append(session_id)


class PlatformCase(unittest.TestCase):
    """One executor on a simulated device, and a client of it. Both clocks move only when a test says so."""

    def setUp(self):
        self.steady = time.monotonic_ns()
        patch = mock.patch('time.monotonic_ns', lambda: self.steady)
        patch.start()
        self.addCleanup(patch.stop)
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.path = self.root / 'catalog.yaml'
        self.path.write_text(yaml.safe_dump({
            'kind': 'platform_catalog', 'version': 1,
            'entries': [dict(id=name, provider='device', resources=['cell']) for name in sorted(ACTIONS)],
        }))
        self.now = 1_800_000_000_000_000_000
        self.device = Device(self.clock)
        self.synced = True
        self.grants = {
            key: Grant(owner, key.encode() * 32, ACTIONS, frozenset({'cell'}))
            for key, owner in [('a', 'app1'), ('b', 'app2'), ('rotated', 'app1')]
        }
        self.grants['limited'] = Grant('limited', b'x'*32, ACTIONS, frozenset())
        self.limits = Limits(page_size=1, max_lease_ms=200)
        self.open()
        self.client = self.connect()

    def clock(self):
        return self.now

    def open(self, db='ledger', **options):
        self.server = PlatformExecutor(self.path, {'device': self.device}, self.root / db,
                                       platform_id='cell', grants=self.grants, clock=self.clock,
                                       synchronized=lambda: self.synced, limits=self.limits, **options)
        self.addCleanup(self.server.close)

    def abandon(self):
        """End the process without its closing stop."""
        self.server._ledger.db.close()
        self.server._closed = True

    def transport(self, name, request):
        self.last = (name, request)
        return self.server.handle(name, request)

    def connect(self, key='a', **options):
        return PlatformClient(options.pop('call', self.transport), platform_id='cell', key_id=key,
                              secret=self.grants[key].secret, required=ACTIONS,
                              clock=self.clock, limits=self.limits, **options)

    def submit(self, key='test'):
        return self.client.submit_task(TASK, ORDER, request_key=key)


class ExecutionTests(PlatformCase):
    def test_concurrent_retries_commit_once_and_progress_is_typed(self):
        with ThreadPoolExecutor(max_workers=4) as pool:
            attempts = list(pool.map(self.submit, ['one'] * 8))
        self.assertEqual(len({a['task_id'] for a in attempts}), 1)
        with self.assertRaisesRegex(PlatformError, 'request_conflict'):
            self.client.submit_task(TASK, dict(ORDER, destination='C'), request_key='one')
        self.server.tick()
        self.assertEqual(self.client.get_task(request_key='one')['progress'], {'phase': 'pick'})
        self.server.tick()
        self.assertEqual(self.submit('one')['result']['location'], 'B')
        for key in ['two', 'three']:
            self.client.cancel_task(self.submit(key)['task_id'])
        self.assertEqual([t['request_key'] for t in self.client.list_tasks()], ['one', 'two', 'three'])
        self.assertEqual(len(self.device.starts), 1)

    def test_retention_never_removes_active_or_duplicate_protection(self):
        original = self.submit()
        task_id = original['task_id']
        self.assertFalse(self.server.expire_task_details(task_id))
        self.server.tick()
        self.assertFalse(self.server.expire_task_details(task_id))
        self.server.tick()
        self.assertTrue(self.server.expire_task_details(task_id))
        self.assertFalse(self.server.expire_task_details(task_id))
        self.server.close()
        self.open()
        duplicate = self.submit()
        self.assertEqual(duplicate['task_id'], task_id)
        self.assertEqual(duplicate['state'], 'succeeded')
        self.assertEqual(duplicate['error'], 'details_expired')
        self.assertNotIn('result', duplicate)
        with self.assertRaisesRegex(PlatformError, 'request_conflict'):
            self.client.submit_task(TASK, dict(ORDER, destination='C'), request_key='test')
        self.server.tick()
        self.assertEqual(self.device.starts, [task_id])

    def test_unavailable_observation_is_not_a_transport_timeout(self):
        def disconnected(*args):
            raise ConnectionError('device offline')

        self.device.observe = disconnected
        with self.assertLogs('r2kernel.platform.executor', level='ERROR'):
            with self.assertRaisesRegex(PlatformError, 'observation_unavailable'):
                self.client.read_observations(MODE)

    def test_exclusive_ledger_and_reconciliation_after_process_loss(self):
        task_id = self.submit()['task_id']
        self.server.tick()
        first = self.server
        with self.assertRaises(sqlite3.OperationalError):
            self.open()
        self.assertIs(self.server, first)
        self.abandon()
        self.open()
        self.server.tick()
        self.assertEqual(self.submit()['state'], 'reconciliation_required')
        with self.assertRaisesRegex(PlatformError, 'resource_busy'):
            self.connect('b').submit_task(TASK, ORDER, request_key='next')
        self.device.location = 'B'
        self.server.tick()
        self.assertEqual(self.submit()['state'], 'succeeded')
        self.assertEqual(self.device.starts, [task_id])

    def test_interruption_after_effect_before_result(self):
        def interrupted(*args):
            self.device.location = 'B'
            raise SystemExit('simulated interruption')
        self.device.inspect = interrupted
        self.submit()
        self.server.tick()
        with self.assertRaises(SystemExit):
            self.server.tick()
        self.server.close()
        self.open()
        self.server.tick()
        self.assertEqual(self.submit()['state'], 'succeeded')
        self.assertEqual(len(self.device.starts), 1)

    def test_task_owner_and_resource_grant_are_independent(self):
        task = self.submit()
        other = self.connect('b')
        self.assertIsNone(other.get_task(task_id=task['task_id']))
        self.assertEqual(other.list_tasks(), [])
        with self.assertRaisesRegex(PlatformError, 'not_found'):
            other.cancel_task(task['task_id'])
        with self.assertRaisesRegex(PlatformError, 'missing_required'):
            self.connect('limited')
        self.assertEqual(self.connect('rotated').get_task(request_key='test'), task)
        with self.assertRaisesRegex(PlatformError, 'resource_busy'):
            other.open_session(DRIVE, request_key='drive', ttl_ms=50)

    def test_cancel_before_dispatch_and_confirmed_completion_race(self):
        task = self.submit()
        self.assertEqual(self.client.cancel_task(task['task_id'])['state'], 'canceled')
        self.server.tick()
        self.assertFalse(self.device.starts)
        task = self.submit('race')
        self.server.tick()
        self.device.location = 'B'
        self.assertTrue(self.client.cancel_task(task['task_id'])['cancel_requested'])
        self.server.tick()
        self.assertEqual(self.submit('race')['state'], 'succeeded')

    def test_lifecycle_cancel_prevents_dispatch_on_resume(self):
        self.submit('queued')
        self.server.cancel_tasks_and_sessions()
        self.server.tick()
        self.assertEqual(self.submit('queued')['state'], 'canceled')
        self.assertFalse(self.device.starts)
        self.submit('running')
        self.server.tick()
        self.server.cancel_tasks_and_sessions()
        self.assertEqual(self.submit('running')['state'], 'canceled')
        lease = self.client.open_session(DRIVE, request_key='lease', ttl_ms=100)
        self.server.cancel_tasks_and_sessions()
        self.assertEqual(self.client.get_session(lease['session_id'])['state'], 'expired')
        self.assertEqual(self.device.expired, [lease['session_id']])

    def test_no_resubmission_on_new_ledger(self):
        self.submit()
        self.server.close()
        self.open('replacement')
        with self.assertRaisesRegex(PlatformError, 'ledger_changed'):
            self.submit()
        self.assertFalse(self.connect().list_tasks())

    def test_contract_and_request_validation(self):
        with self.assertRaisesRegex(PlatformError, 'unknown field'):
            self.client.submit_task(TASK, dict(ORDER, station='TYPO'), request_key='one')
        with self.assertRaisesRegex(PlatformError, 'payload_too_large'):
            self.client.submit_task(TASK, dict(ORDER, source='x'*9000), request_key='one')
        self.server._wire.fingerprints[TASK] = '{}'
        with self.assertRaisesRegex(PlatformError, 'contract_mismatch'):
            self.connect()
        self.assertFalse(self.device.starts)

    def test_procedure_specific_fields_are_checked_before_dispatch(self):
        for method, fields in (
            ('get_task', {'task_id': 't', 'request_key': 'key'}),
            ('get_task', {}),
            ('list_tasks', {'generation': self.client.generation}),
            ('read_observations', dict(self.client._action(MODE), request_key='extra')),
            ('submit_task', dict(self.client._action(TASK), request_key='missing-payload')),
            ('set_state', dict(self.client._action(MODE, {'mode': 'manual'}), request_key='missing-revision')),
        ):
            with self.subTest(method=method), self.assertRaisesRegex(PlatformError, 'invalid_argument'):
                self.client._request(method, **fields)
        self.assertEqual(self.client.list_tasks(), [])
        self.assertFalse(self.device.starts)

    def test_signed_reply_with_fields_for_another_method_is_rejected(self):
        def malformed(procedure, request):
            reply = self.server.handle(procedure, request)
            if procedure == 'read_observations':
                reply['items'][0]['task_id'] = 'unexpected'
                reply['signature'] = self.server._wire.signature(
                    self.grants['a'].secret, procedure, reply, reply_to=request['nonce'])
            return reply

        with self.assertRaisesRegex(PlatformError, 'contract_mismatch'):
            self.connect(call=malformed).read_observations(MODE)

    def test_tampering_replay_and_clock(self):
        method, request = self.last
        with self.assertRaisesRegex(PlatformError, 'unauthenticated'):
            self.transport(method, dict(request, key_id='b'))
        self.assertEqual(self.transport(method, request)['code'], 'replay')
        self.now += self.limits.request_ms * 1_000_000
        self.assertEqual(self.transport(method, request)['code'], 'expired')
        with self.assertRaisesRegex(PlatformError, 'unauthenticated_reply'):
            self.connect(call=lambda p, r: dict(self.transport(p, r), generation='changed'))

    def test_approval_callback_sees_actual_payload_and_not_retries(self):
        self.server.close()
        calls = []
        def approve(owner, action, key, value):
            calls.append((owner, action, key, value))
            return key == 'ok'
        self.open(approve=approve)
        with self.assertRaisesRegex(PlatformError, 'permission_denied'):
            self.submit('no')
        self.submit('ok')
        self.submit('ok')
        self.assertEqual(calls, [('app1', TASK, key, ORDER) for key in ('no', 'ok')])

    def test_refused_packet_cannot_be_replayed_on_recovery(self):
        task = self.submit()
        with self.assertRaisesRegex(PlatformError, 'resource_busy'):
            self.submit('later')
        refused = self.last
        self.client.cancel_task(task['task_id'])
        self.server.close()
        self.open()
        self.assertEqual(self.transport(*refused)['code'], 'replay')
        self.assertIsNone(self.client.get_task(request_key='later'))
        self.assertEqual(self.submit('later')['state'], 'queued')

    def test_recheck_grants_when_recovering_undispatched_task(self):
        self.submit()
        self.server.close()
        del self.grants['a'], self.grants['rotated']
        self.open()
        self.server.tick()
        self.assertEqual(self.device.starts, [])
        self.connect('b').submit_task(TASK, ORDER, request_key='next')

    def test_unconfirmed_stop_blocks_other_writers(self):
        session = self.client.open_session(DRIVE, request_key='drive', ttl_ms=100)
        expire = self.device.expire_session

        def unavailable(*args):
            raise ConnectionError('device disconnected')

        self.device.expire_session = unavailable
        with self.assertLogs('r2kernel.platform.executor', level='ERROR'):
            self.assertEqual(self.client.close_session(session['session_id'])['state'], 'closing')
            with self.assertRaisesRegex(PlatformError, 'resource_busy'):
                self.submit()
        self.device.expire_session = expire
        self.server.tick()
        self.assertEqual(self.device.expired, [session['session_id']])
        self.submit()

    def test_recover_open_lease_after_abrupt_loss(self):
        session = self.client.open_session(DRIVE, request_key='drive', ttl_ms=100)
        self.client.update_session(session['session_id'], REFERENCE, sequence=4)
        with self.assertRaises(sqlite3.OperationalError):
            self.open()
        self.assertEqual(self.device.expired, [], 'a second process must not stop the device of the first')
        # Simulate losing the worker's volatile sequence and bypass its close callback.
        self.abandon()
        self.open()
        self.assertEqual(self.device.expired, [session['session_id']])
        with self.assertRaisesRegex(PlatformError, 'generation_changed'):
            self.client.update_session(session['session_id'], REFERENCE, sequence=5)
        self.submit()

    def test_recovering_state_keeps_the_accepted_cas_token(self):
        def interrupted(*args):
            self.device.mode = 'manual'
            raise SystemExit('before result')

        self.device.set_state = interrupted
        ack = self.client.set_state(MODE, {'mode': 'manual'}, request_key='manual', revision=0)
        with self.assertRaises(SystemExit):
            self.server.tick()
        self.server.close()
        self.open()
        self.server.tick()
        observed = self.client.read_observations(MODE)
        self.assertEqual(observed['desired_revision'], ack['revision'])
        self.assertEqual(observed['desired_state'], 'succeeded')

    def test_state_revision_commit_is_distinct_from_observation(self):
        def set_mode(mode, key, rev):
            return self.client.set_state(MODE, {'mode': mode}, request_key=key, revision=rev)
        accepted = set_mode('manual', 'one', 0)
        self.assertEqual(accepted['revision'], 1)
        self.assertEqual(set_mode('manual', 'one', 0), accepted)
        before = self.client.read_observations(MODE)
        self.assertEqual((before['desired_revision'], before['revision'], before['payload']['mode']), (1, 7, 'automatic'))
        self.server.tick()
        self.assertEqual(self.client.read_observations(MODE)['payload']['mode'], 'manual')
        with self.assertRaisesRegex(PlatformError, 'revision_conflict'):
            set_mode('automatic', 'two', 0)
        set_mode('invalid', 'two', 1)
        self.server.tick()
        self.assertEqual(self.client.read_observations(MODE)['error'], 'invalid_mode')

    def test_session_fencing_and_expiry(self):
        session = self.client.open_session(DRIVE, request_key='lease', ttl_ms=100)
        self.assertEqual(self.client.open_session(DRIVE, request_key='lease', ttl_ms=100), session)
        sid = session['session_id']
        self.client.update_session(sid, REFERENCE, sequence=1)
        with self.assertRaisesRegex(PlatformError, 'stale_reference'):
            self.client.update_session(sid, REFERENCE, sequence=1)
        with self.assertRaisesRegex(PlatformError, 'not_found'):
            self.connect('b').get_session(sid, generation=session['generation'])
        self.now += 100_000_000
        self.server.tick()
        self.assertEqual(self.device.expired, [sid])
        self.assertEqual(self.client.get_session(sid)['state'], 'expired')
        self.assertEqual(self.device.references, [(sid, 1, self.now)])
        self.submit()

    def test_clock_loss_and_provider_restart_invalidate_lease(self):
        old = self.client.open_session(DRIVE, request_key='one', ttl_ms=100)
        self.synced = False
        self.server.tick()
        self.synced = True
        self.assertEqual(self.device.expired, [old['session_id']])
        current = self.client.open_session(DRIVE, request_key='two', ttl_ms=100)
        self.server.close()
        self.open()
        with self.assertRaisesRegex(PlatformError, 'generation_changed'):
            self.client.update_session(current['session_id'], REFERENCE, sequence=2)
        with self.assertRaisesRegex(PlatformError, 'generation_changed'):
            self.connect().open_session(DRIVE, request_key='two', ttl_ms=100)
        self.assertFalse(self.device.references)
