"""A stop reaches the device whatever is known about the work, and nobody takes an unconfirmed stop for a success."""
from __future__ import annotations

import sqlite3
import time
from unittest import mock

from r2kernel.platform import Observation, Outcome
from test_platform_execution import DRIVE, MODE, TASK, PlatformCase

LOG = 'r2kernel.platform.executor'


class Robot:
    """Moves from start until a stop arrives. The replies of the named methods are lost."""

    def __init__(self):
        self.moving, self.calls, self.lost = False, [], set()
        self.evidence = Outcome('running')

    def _answer(self, method, outcome):
        self.calls.append(method)
        if method in self.lost:
            raise TimeoutError(f'the reply of {method} was lost')
        return outcome

    def start(self, *_args):
        self.moving = True
        return self._answer('start', Outcome('running'))

    def inspect(self, *_args):
        return self._answer('inspect', Outcome('running'))

    def reconcile(self, *_args):
        return self._answer('reconcile', self.evidence if self.moving else Outcome('canceled'))

    def cancel(self, *_args):
        if 'cancel' not in self.lost:
            self.moving = False
        return self._answer('cancel', Outcome('canceled'))


class StopCase(PlatformCase):
    def setUp(self):
        super().setUp()
        self.robot = Robot()
        for method in ('start', 'inspect', 'reconcile', 'cancel'):
            setattr(self.device, method, getattr(self.robot, method))

    def task(self, key='test'):
        return self.client.get_task(request_key=key)

    def items(self):
        self.server.tick()
        return [(item['kind'], item['state'], item['reason']) for item in self.server.reservations()['items']]

    def release(self):
        [item] = self.server.reservations()['items']
        self.server.request_release(dict(request_id='r-1', task_id=item['task_id'], revision=item['revision'],
                                         reason='checked', requested_by_uid=0, requested_monotonic_ns=time.monotonic_ns()))
        with self.assertLogs(LOG, level='WARNING'):
            self.server.tick()
        return self.server.reservations()['last_release']


class StopTests(StopCase):
    def uncertain(self, key):
        """A moving robot whose last status reply was lost."""
        self.submit(key)
        self.server.tick()
        self.robot.lost = {'inspect'}
        with self.assertLogs(LOG, level='ERROR'):
            self.server.tick()
        self.assertEqual((self.task(key)['state'], self.robot.moving), ('reconciliation_required', True))

    def test_a_stop_does_not_wait_for_a_known_outcome(self):
        stops = {'platform': lambda _key: self.server.cancel_tasks_and_sessions(),
                 'app': lambda key: self.client.cancel_task(self.task(key)['task_id']) and self.server.tick()}
        for lost, evidence in ((set(), 'running'), (set(), 'reconciliation_required'), ({'inspect', 'reconcile'}, 'running')):
            for caller, stop in stops.items():
                key = f'{caller}, {lost or evidence}'
                with self.subTest(key):
                    self.uncertain(key)
                    self.robot.lost, self.robot.evidence = lost, Outcome(evidence)
                    stop(key)
                    self.assertFalse(self.robot.moving)
                    self.assertEqual(self.task(key)['state'], 'canceled')
        self.uncertain('close')
        self.server.close()
        self.assertFalse(self.robot.moving)

    def test_a_stop_reaches_the_device_after_a_restart(self):
        self.submit()
        self.server.tick()
        self.abandon()
        self.robot.evidence = Outcome('reconciliation_required')
        self.open()
        self.assertTrue(self.server.cancel_tasks_and_sessions())
        self.assertFalse(self.robot.moving)

    def test_a_lost_stop_is_reported_and_repeated(self):
        self.submit()
        self.server.tick()
        self.robot.lost = {'cancel'}
        with self.assertLogs(LOG, level='ERROR') as logged:
            self.assertIs(self.server.cancel_tasks_and_sessions(), False)
            for _ in range(5):
                self.server.tick()
        self.assertEqual((self.robot.calls.count('cancel'), len(logged.records)), (6, 1))
        self.assertTrue(self.robot.moving)
        self.robot.lost = set()
        self.server.tick()
        self.assertFalse(self.robot.moving)
        self.assertIs(self.server.cancel_tasks_and_sessions(), True)

    def test_a_session_counts_and_a_state_change_does_not(self):
        self.device.expire_session = mock.Mock(side_effect=ConnectionError('offline'))
        self.client.open_session(DRIVE, request_key='drive', ttl_ms=100)
        with self.assertLogs(LOG, level='ERROR'):
            self.assertIs(self.server.cancel_tasks_and_sessions(), False)
        with self.assertLogs(LOG, level='WARNING') as logged:
            self.server.close()
        self.assertIn('before every device has confirmed', logged.output[-1])
        self.device.expire_session = lambda *args: None
        self.open()
        self.client.describe_catalog()
        self.device.set_state = self.device.reconcile = lambda *args: Outcome('running')
        self.client.set_state(MODE, {'mode': 'manual'}, request_key='mode', revision=0)
        self.server.tick()
        self.assertIs(self.server.cancel_tasks_and_sessions(), True)

    def test_a_canceled_task_that_never_ends_can_be_released(self):
        self.submit()
        self.server.tick()
        self.assertEqual(self.items(), [])
        self.device.cancel = mock.Mock(return_value=Outcome('running'))
        self.client.cancel_task(self.task()['task_id'])
        self.assertEqual(self.items(), [('task', 'running', 'cancel_unconfirmed')])
        self.device.cancel.reset_mock()
        self.assertEqual(self.release()['result'], 'released')
        self.device.cancel.assert_called_once()  # The evidence for the release.
        self.assertEqual((self.task()['state'], self.task()['error']), ('failed', 'released_by_operator'))
        self.submit('next')

    def test_a_state_change_that_never_ends_can_be_released(self):
        self.device.set_state = self.device.reconcile = lambda *args: Outcome('running')
        self.client.set_state(MODE, {'mode': 'manual'}, request_key='mode', revision=0)
        self.assertEqual(self.items(), [('state', 'running', 'still_running')])
        self.assertEqual(self.release()['result'], 'released')
        observed = self.client.read_observations(MODE)
        self.assertEqual((observed['desired_state'], observed['error']), ('failed', 'released_by_operator'))
        self.client.set_state(MODE, {'mode': 'automatic'}, request_key='back', revision=observed['desired_revision'])


class EvidenceTests(StopCase):
    def test_a_final_answer_survives_a_failed_write(self):
        self.submit()
        self.server.tick()
        done = Outcome('succeeded', result={'location': 'B', 'material_id': 'part-1'})
        # The device forgets the task as soon as it has answered.
        self.device.inspect = mock.Mock(side_effect=[done])
        self.device.reconcile = self.device.cancel = lambda *args: Outcome('failed', error='unknown_task')
        self.server._ledger.db.execute('PRAGMA query_only=ON')
        with self.assertRaises(sqlite3.OperationalError):
            self.server.tick()
        self.server._ledger.db.execute('PRAGMA query_only=OFF')
        self.server.tick()
        self.assertEqual((self.task()['state'], self.task()['result']['location']), ('succeeded', 'B'))

    def test_an_earlier_lease_ends_also_when_the_ledger_cannot_be_written(self):
        session = self.client.open_session(DRIVE, request_key='drive', ttl_ms=100)
        self.abandon()
        full = mock.patch('r2kernel.platform._ledger.Ledger.write', side_effect=sqlite3.OperationalError('disk is full'))
        with full, self.assertRaisesRegex(sqlite3.OperationalError, 'full'):
            self.open()
        self.assertEqual(self.device.expired, [session['session_id']])
        self.open()
        self.assertEqual(self.device.expired, [session['session_id']] * 2)
        self.submit()

    def test_a_wrong_observation_is_not_the_fault_of_the_app(self):
        for reading in (None, Observation({'mode': 5}, self.now, 1), Observation({'wrong': 'x'}, self.now, 1),
                        Observation({'mode': 'manual'}, None, 1)):
            with self.subTest(reading=reading), self.assertLogs(LOG, level='ERROR') as logged:
                self.device.observe = lambda *args: reading
                with self.assertRaisesRegex(Exception, 'observation_unavailable'):
                    self.client.read_observations(MODE)
                self.assertIn('invalid observation', logged.output[0])


del StopCase, PlatformCase
