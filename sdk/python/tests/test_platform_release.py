"""An operator frees a resource whose task has an unknown outcome."""
from __future__ import annotations

import json
import sqlite3
import time
from pathlib import Path
from unittest import mock

import yaml

from r2kernel.platform import Grant, Outcome, PlatformError
from test_platform_execution import ACTIONS, DRIVE, MODE, ORDER, REFERENCE, TASK, PlatformCase

LOG = 'r2kernel.platform.executor'


class ReleaseCase(PlatformCase):
    def catalog(self, **resources):
        entries = [dict(id=action, provider='device', resources=resources[name])
                   for name, action in (('task', TASK), ('mode', MODE), ('drive', DRIVE)) if name in resources]
        self.path.write_text(yaml.safe_dump({'kind': 'platform_catalog', 'version': 1, 'entries': entries}))

    def restart(self):
        self.abandon()
        self.open()

    def items(self):
        return self.server.reservations()['items']

    def release(self, item, *, reason='arm checked', tick=True, **changes):
        request = dict(request_id='r-1', task_id=item['task_id'], revision=item['revision'], reason=reason,
                       requested_by_uid=0, requested_monotonic_ns=time.monotonic_ns())
        self.server.request_release(dict(request, cmd='platform_release', subsystem='executor', **changes))
        if tick:
            self.server.tick()
            return self.server.reservations()['last_release']

    def records(self):
        rows = self.server._ledger.db.execute('SELECT * FROM releases').fetchall()
        return [dict(row) for row in rows]


class ReleaseTests(ReleaseCase):
    def unresolved(self):
        """A task that was running when the executor ended."""
        self.submit()
        self.server.tick()
        self.restart()
        self.server.tick()
        [item] = self.items()
        return item

    def test_a_release_ends_the_task_and_frees_the_resource(self):
        self.assertEqual(self.server.reservations(), {'items': [], 'last_release': None})
        item = self.unresolved()
        self.assertEqual((item['action_id'], item['kind'], item['resources'], item['reason']),
                         (TASK, 'task', ['cell'], 'outcome_unknown'))
        with self.assertRaisesRegex(PlatformError, 'resource_busy'):
            self.submit('next')
        with self.assertLogs(LOG, level='WARNING') as logged:
            answer = self.release(item, reason='arm checked, stands still')
        self.assertEqual(answer, dict(result='released', request_id='r-1', task_id=item['task_id']))
        self.assertIn('arm checked, stands still', logged.output[0])
        self.assertEqual(self.items(), [])
        self.assertEqual(self.records(), [dict(
            action=item['task_id'], released_ns=self.now, user='root (uid 0)', reason='arm checked, stands still',
            unresolved='outcome_unknown')])
        # The App sees an ended task. Its request key still never repeats the action.
        self.restart()
        ended = self.submit()
        self.assertEqual((ended['task_id'], ended['state'], ended['error']),
                         (item['task_id'], 'failed', 'released_by_operator'))
        self.assertEqual(self.device.starts, [item['task_id']])
        self.submit('next')
        self.server.tick()
        self.assertEqual(len(self.device.starts), 2)

    def test_an_outcome_that_is_known_by_now_is_recorded_instead(self):
        item = self.unresolved()
        self.device.location = 'B'
        self.assertEqual(self.release(item), dict(
            result='resolved', state='succeeded', request_id='r-1', task_id=item['task_id']))
        self.assertEqual(self.submit()['result']['location'], 'B')
        # Between the list and the request another tick may already have found it.
        self.assertEqual(self.release(item)['result'], 'resolved')
        self.assertEqual(self.records(), [])

    def test_a_running_changed_or_unknown_task_is_not_released(self):
        item = self.unresolved()
        self.assertEqual(self.release(item, revision=1)['error'], 'task_changed')
        self.assertEqual(self.release(item, task_id='f' * 32)['error'], 'not_found')
        self.device.reconcile = lambda *args: Outcome('running')
        self.device.inspect = self.device.reconcile
        self.assertEqual(self.release(item)['error'], 'task_running')
        self.assertEqual(self.release(item)['error'], 'task_running')
        self.assertEqual((self.items(), self.records()), ([], []))
        with self.assertRaisesRegex(PlatformError, 'resource_busy'):
            self.submit('next')
        for malformed in ({'revision': '3'}, {'reason': None}, {'requested_by_uid': True}):
            with self.subTest(malformed=malformed), self.assertRaisesRegex(PlatformError, 'invalid_argument'):
                self.release(item, tick=False, **malformed)

    def test_only_a_task_that_ran_again_needs_another_look(self):
        item = self.unresolved()
        # A new reason and a cancel request are new revisions of the same uncertainty.
        self.device.reconcile = lambda *args: Outcome('reconciliation_required', error='arm_unconfirmed')
        self.server.tick()
        unknown = self.device.cancel = self.device.reconcile
        self.client.cancel_task(item['task_id'])
        self.server.tick()
        [later] = self.items()
        self.assertEqual((later['reason'], later['revision']), ('arm_unconfirmed', item['revision'] + 2))
        self.device.reconcile = lambda *args: Outcome('running')
        self.server.tick()
        self.assertEqual([item['reason'] for item in self.items()], ['cancel_unconfirmed'])
        self.device.reconcile = unknown
        self.server.tick()
        [again] = self.items()
        self.assertEqual(self.release(later)['error'], 'task_changed')
        self.server.tick()
        self.assertEqual(self.release(again)['result'], 'released')

    def test_a_reason_that_changes_after_the_list_does_not_refuse_the_release(self):
        item = self.unresolved()
        self.device.reconcile = lambda *args: Outcome('reconciliation_required', error='arm_unconfirmed')
        self.server.tick()
        self.assertEqual(self.release(item)['result'], 'released')

    def test_a_provider_that_cannot_answer_does_not_block_the_release(self):
        def offline(*args):
            raise ConnectionError('device offline')

        self.device.reconcile = offline
        with self.assertLogs(LOG, level='ERROR'):
            item = self.unresolved()
            self.assertEqual(item['reason'], 'provider_uncertain')
            self.server.tick()
            self.assertEqual(self.items(), [item], 'the same uncertainty is no new revision')
            self.assertEqual(self.release(item)['result'], 'released')

    def test_a_late_or_forgotten_request_changes_nothing(self):
        item = self.unresolved()
        # Also when the message reached a suspended executor only now.
        for age_ns in (10_100_000_000, -1_000_000_000):
            self.assertEqual(self.release(item, requested_monotonic_ns=time.monotonic_ns() - age_ns)['error'], 'expired')
        self.release(item, tick=False)
        self.restart()
        self.server.tick()
        [same] = self.items()
        self.assertEqual(same['task_id'], item['task_id'])
        self.assertIsNone(self.server.reservations()['last_release'])
        self.assertEqual(self.records(), [])

    def test_a_state_change_can_be_released(self):
        def interrupted(*args):
            raise SystemExit('before the effect')

        self.device.set_state = interrupted
        self.client.set_state(MODE, {'mode': 'manual'}, request_key='manual', revision=0)
        with self.assertRaises(SystemExit):
            self.server.tick()
        self.restart()
        self.server.tick()
        [item] = self.items()
        self.assertEqual(item['kind'], 'state')
        self.assertEqual(self.release(item)['result'], 'released')
        observed = self.client.read_observations(MODE)
        self.assertEqual((observed['desired_state'], observed['error']), ('failed', 'released_by_operator'))
        self.client.set_state(MODE, {'mode': 'manual'}, request_key='again', revision=observed['desired_revision'])

    def test_a_closed_executor_reports_nothing(self):
        self.server.close()
        self.assertIsNone(self.server.reservations())


class ChangedContractTests(ReleaseCase):
    """The deployment changes while a task is unresolved."""

    def setUp(self):
        super().setUp()
        self.server.close()
        everything = frozenset({'arm', 'hand', 'cell', 'base'})
        self.grants = {key: Grant(grant.owner, grant.secret, ACTIONS, everything) for key, grant in self.grants.items()}
        self.catalog(task=['arm'], mode=['cell'], drive=['base'])
        self.reopen()
        self.reconcile = self.device.reconcile
        self.device.reconcile = mock.Mock(side_effect=AssertionError('the stored input may not match'))

    def start_and_change(self, **resources):
        self.submit()
        self.server.tick()
        self.abandon()
        self.catalog(**resources)
        self.reopen()
        self.server.tick()
        [item] = self.items()
        self.assertEqual((item['reason'], item['resources']), ('contract_changed', ['arm']))
        return item

    def set_mode(self, key='mode', revision=0):
        self.client.set_state(MODE, {'mode': 'manual'}, request_key=key, revision=revision)

    def test_only_the_reserved_resource_stays_blocked(self):
        item = self.start_and_change(task=['arm', 'hand'], mode=['cell'], drive=['base'])
        self.set_mode()
        self.server.tick()
        self.assertEqual(self.client.read_observations(MODE)['desired_state'], 'succeeded')
        with self.assertRaisesRegex(PlatformError, 'resource_busy'):
            self.submit('next')
        with self.assertLogs(LOG, level='WARNING'):
            self.assertEqual(self.release(item)['result'], 'released')
        self.assertEqual(self.records()[0]['unresolved'], 'contract_changed')
        self.submit('next')
        self.device.reconcile.assert_not_called()

    def test_a_renamed_resource_blocks_every_action_until_the_release(self):
        # Nothing tells that "hand" is the device that was called "arm".
        item = self.start_and_change(task=['hand'], mode=['cell'], drive=['base'])
        for accept in (lambda: self.submit('next'), self.set_mode,
                       lambda: self.client.open_session(DRIVE, request_key='drive', ttl_ms=100)):
            with self.assertRaisesRegex(PlatformError, 'resource_busy'):
                accept()
        with self.assertLogs(LOG, level='WARNING'):
            self.release(item)
        self.submit('next')
        self.set_mode('later')

    def test_the_earlier_version_can_still_resolve_the_task(self):
        self.start_and_change(task=['arm', 'hand'], mode=['cell'], drive=['base'])
        self.server.close()
        self.catalog(task=['arm'], mode=['cell'], drive=['base'])
        self.device.reconcile = self.reconcile
        self.device.location = 'B'
        self.open()
        self.server.tick()
        self.assertEqual(self.submit()['state'], 'succeeded')
        self.assertEqual(self.items(), [])

    def test_a_task_that_never_started_needs_no_operator(self):
        self.submit()
        self.abandon()
        self.catalog(task=['hand'], mode=['cell'], drive=['base'])
        self.open()
        self.server.tick()
        self.assertEqual(self.items(), [])
        [row] = self.server._ledger.db.execute('SELECT state,error FROM actions').fetchall()
        self.assertEqual(tuple(row), ('failed', 'contract_changed'))
        self.submit('next')
        self.assertEqual(self.device.starts, [])

    def test_a_drive_session_is_stopped_while_a_provider_can_stop_it(self):
        session = self.client.open_session(DRIVE, request_key='drive', ttl_ms=100)
        self.client.update_session(session['session_id'], REFERENCE, sequence=1)
        self.abandon()
        self.catalog(task=['arm'], mode=['cell'], drive=['base', 'cell'])
        self.reopen()
        self.assertEqual(self.device.expired, [session['session_id']])
        self.assertEqual(self.items(), [])

        session = self.client.open_session(DRIVE, request_key='again', ttl_ms=100)
        self.abandon()
        self.catalog(task=['arm'], mode=['cell'])
        self.open()
        [item] = self.items()
        self.assertEqual((item['task_id'], item['kind'], item['reason']),
                         (session['session_id'], 'session', 'contract_changed'))
        with self.assertLogs(LOG, level='WARNING'):
            self.assertEqual(self.release(item)['result'], 'released')
        self.assertEqual(self.items(), [])

    def reopen(self):
        self.open()
        self.client = self.connect()


del ReleaseCase, PlatformCase
