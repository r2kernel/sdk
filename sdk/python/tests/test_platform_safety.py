"""The executor keeps devices safe when a clock, a provider, the ledger or the process fails."""
from __future__ import annotations

from contextlib import contextmanager
import sqlite3
import stat
from unittest import mock

import yaml

from r2kernel.platform import Grant, Limits, Outcome, PlatformError
from test_platform_execution import DRIVE, MODE, ORDER, REFERENCE, TASK, PlatformCase

LOG = 'r2kernel.platform.executor'
MS = 1_000_000


def raising(error):
    def call(*_args):
        raise error
    return call


class SafetyCase(PlatformCase):
    """Each Action has its own device."""

    def setUp(self):
        super().setUp()
        self.reopen(task=['arm'], mode=['cell'], drive=['base'])

    def reopen(self, **resources):
        self.server.close()
        self.path.write_text(yaml.safe_dump({'kind': 'platform_catalog', 'version': 1, 'entries': [
            dict(id=action, provider='device', resources=resources[name])
            for name, action in (('task', TASK), ('mode', MODE), ('drive', DRIVE)) if name in resources]}))
        everything = frozenset({'arm', 'hand', 'cell', 'base'})
        self.grants = {key: Grant(grant.owner, grant.secret, grant.actions, everything)
                       for key, grant in self.grants.items()}
        self.open()
        self.client = self.connect() if len(resources) == 3 else self.client

    def advance(self, ms):
        self.now += ms * MS
        self.steady += ms * MS

    def drive(self, key='drive', ttl_ms=100):
        return self.client.open_session(DRIVE, request_key=key, ttl_ms=ttl_ms)['session_id']

    def set_mode(self, key='mode', revision=0):
        return self.client.set_state(MODE, {'mode': 'manual'}, request_key=key, revision=revision)

    def locks(self):
        return {row['resource'] for row in self.server._ledger.db.execute('SELECT resource FROM locks')}

    @contextmanager
    def read_only_ledger(self):
        self.server._ledger.db.execute('PRAGMA query_only=ON')
        try:
            yield
        finally:
            if not self.server._closed:
                self.server._ledger.db.execute('PRAGMA query_only=OFF')

    def code(self, call, *args, **options):
        with self.assertRaises(PlatformError) as caught:
            call(*args, **options)
        return caught.exception.code


class LedgerFailureTests(SafetyCase):
    def setUp(self):
        super().setUp()
        self.reopen(task=['arm'], mode=['cell'], drive=['base'])
        self.canceled = []
        self.device.cancel = lambda action, task_id, payload: self.canceled.append(task_id) or Outcome('canceled')
        self.device.inspect = lambda *args: Outcome('running', progress={'phase': 'pick'})

    def test_every_device_gets_its_stop_when_the_ledger_cannot_be_written(self):
        task, sid = self.submit()['task_id'], self.drive()
        self.server.tick()
        with self.read_only_ledger():
            with self.assertRaises(sqlite3.OperationalError):
                self.server.cancel_tasks_and_sessions()
        self.assertEqual((self.device.expired, self.canceled), ([sid], [task]))
        # Nothing is free before it is written. A later step finds the ledger again.
        self.assertEqual(self.locks(), {'arm', 'base'})
        self.assertEqual(self.code(self.client.update_session, sid, REFERENCE, sequence=1), 'stale_reference')
        self.server.tick()
        self.assertEqual(self.locks(), set())
        self.assertEqual(self.client.get_task(task_id=task)['state'], 'canceled')
        self.assertEqual(self.client.get_session(sid)['state'], 'expired')

    def test_one_failed_step_does_not_end_the_tick(self):
        sid, task = self.drive(), self.submit()['task_id']
        self.server.tick()
        self.advance(100)
        inspected = []
        self.device.inspect = lambda action, task_id, payload: inspected.append(task_id) or Outcome('running')
        with self.read_only_ledger(), self.assertRaises(sqlite3.OperationalError):
            self.server.tick()
        self.assertEqual((self.device.expired, inspected), ([sid], [task]))

    def test_close_stops_every_device_before_it_reports_the_failure(self):
        sid = self.drive()
        with self.read_only_ledger(), self.assertRaises(sqlite3.OperationalError):
            self.server.close()
        self.assertEqual(self.device.expired, [sid])

    def test_an_app_gets_a_signed_answer_and_its_cancel_still_reaches_the_device(self):
        task, sid = self.submit()['task_id'], self.drive()
        self.server.tick()
        with self.read_only_ledger():
            self.assertEqual(self.code(self.client.cancel_task, task), 'unavailable')
            self.assertEqual(self.code(self.set_mode), 'unavailable')
            self.assertEqual(self.client.close_session(sid)['state'], 'closing')
            self.assertEqual(self.device.expired, [sid])
            with self.assertRaises(sqlite3.OperationalError):
                self.server.tick()
        self.assertEqual(self.canceled, [task])
        self.server.tick()
        self.assertEqual(self.client.get_task(task_id=task)['state'], 'canceled')

    def test_a_canceled_task_that_was_only_queued_never_starts(self):
        self.submit()
        with self.read_only_ledger(), self.assertRaises(sqlite3.OperationalError):
            self.server.cancel_tasks_and_sessions()
        self.server.tick()
        self.assertEqual((self.device.starts, self.submit()['state']), ([], 'canceled'))


class DispatchTests(SafetyCase):
    def test_queued_work_ends_with_the_process(self):
        for lose, end in ((lambda: self.server.close(), ('canceled', None)), (self.abandon, ('failed', 'interrupted'))):
            with self.subTest(end=end):
                self.setUp()
                self.submit()
                self.set_mode()
                lose()
                self.advance(14 * 3600 * 1000)
                self.open()
                self.client = self.connect()
                self.server.tick()
                self.assertEqual((self.device.starts, self.device.mode), ([], 'automatic'))
                ended = self.submit()
                self.assertEqual((ended['state'], ended.get('error')), end)
                observed = self.client.read_observations(MODE)
                self.assertEqual((observed['desired_state'], observed['error']), ('failed', 'interrupted'))
                self.submit('again')
                self.set_mode('mode again', observed['desired_revision'])
                self.server.tick()
                self.assertEqual((len(self.device.starts), self.device.mode), (1, 'manual'))

    def test_queued_work_does_not_start_after_the_deadline_of_its_request(self):
        for name, wait in (('late tick', lambda: self.advance(self.limits.request_ms)),
                           ('clock set back', self.set_back)):
            with self.subTest(name):
                self.submit(name)
                wait()
                self.server.tick()
                ended = self.submit(name)
                self.assertEqual((ended['state'], ended['error'], self.device.starts), ('failed', 'expired', []))
        self.synced = True
        self.submit('waits for the clock')
        self.synced = False
        self.server.tick()
        self.synced = True
        self.server.tick()
        self.assertEqual(len(self.device.starts), 1)

    def set_back(self):
        self.steady += self.limits.request_ms * MS
        self.now -= 3600 * 1000 * MS

    def test_a_cancel_from_inside_a_provider_keeps_the_resource_until_the_device_confirms(self):
        def start(action, task_id, payload):
            self.server.cancel_tasks_and_sessions()
            return Outcome('running', progress={'phase': 'pick'})

        self.device.start = start
        task = self.submit()['task_id']
        self.server.tick()
        running = self.client.get_task(task_id=task)
        self.assertEqual((running['state'], running['cancel_requested']), ('running', True))
        self.assertEqual(self.code(self.submit, 'second'), 'resource_busy')
        self.server.tick()
        self.assertEqual(self.client.get_task(task_id=task)['state'], 'canceled')

    def test_work_that_ends_during_the_call_of_another_provider_does_not_start(self):
        def set_state(*_args):
            self.server.cancel_tasks_and_sessions()
            return Outcome('succeeded')

        self.device.set_state = set_state
        self.set_mode()
        self.submit()
        self.server.tick()
        self.assertEqual((self.device.starts, self.submit()['state']), ([], 'canceled'))

    def test_a_provider_cannot_tick_or_close_its_executor(self):
        for method in (lambda: self.server.tick(), lambda: self.server.close()):
            self.device.observe = lambda *args: method()
            with self.assertLogs(LOG, level='ERROR') as logged:
                self.device.start = lambda *args: method()
                self.submit(str(method))
                self.server.tick()
            self.assertIn('A provider must not call', logged.output[0])
            self.server.close()
            self.open(str(id(method)))
            self.client = self.connect()

    def test_stored_input_that_is_too_large_now_does_not_stop_the_others(self):
        self.submit()
        self.server.tick()
        self.abandon()
        self.limits = Limits(inner_bytes=8, page_size=1, max_lease_ms=200)
        self.device.reconcile = raising(AssertionError('must not see the input'))
        with self.assertLogs(LOG, level='ERROR'):
            self.open()
            self.server.tick()
        self.server.tick()
        [item] = self.server.reservations()['items']
        self.assertEqual((item['action_id'], item['reason']), (TASK, 'provider_uncertain'))


class ClockTests(SafetyCase):
    def test_a_lease_ends_when_the_clock_is_set_back(self):
        sid = self.drive()
        self.client.update_session(sid, REFERENCE, sequence=1)
        self.now -= 3600 * 1000 * MS
        self.server.tick()
        self.assertEqual(self.device.expired, [])
        self.steady += 100 * MS
        self.server.tick()
        self.assertEqual(self.device.expired, [sid])

    def test_an_app_can_stop_its_work_without_a_synchronized_clock(self):
        task = self.submit()['task_id']
        self.server.tick()
        self.synced = False
        self.now += 3600 * 1000 * MS  # The app clock is somewhere else.
        self.client._clock = lambda: self.now - 1800 * 1000 * MS
        self.assertTrue(self.client.cancel_task(task)['cancel_requested'])
        cancel = self.last
        self.assertEqual(self.transport(*cancel)['code'], 'replay')
        self.server.tick()
        self.assertEqual(self.client.get_task(task_id=task)['state'], 'canceled')
        for call in (self.submit, self.set_mode, self.drive, lambda: self.client.read_observations(MODE)):
            self.assertEqual(self.code(call), 'expired')
        # The deadline counts again with the clock.
        self.synced = True
        self.assertEqual(self.code(self.client.get_task, task_id=task), 'expired')

    def test_an_app_can_close_its_session_without_a_synchronized_clock(self):
        sid = self.drive()
        self.synced = False
        self.assertIn(self.client.close_session(sid)['state'], ('closed', 'expired'))
        self.assertEqual(self.client.get_session(sid)['state'], 'expired')
        self.assertEqual(self.device.expired, [sid])

    def test_a_clock_that_fails_counts_as_not_synchronized(self):
        task, sid = self.submit()['task_id'], self.drive()
        self.device.inspect = lambda *args: Outcome('running')
        self.server.tick()
        self.server._clock = raising(OSError('no clock'))
        with self.assertLogs(LOG, level='ERROR') as logged:
            self.server.tick()
            self.server.cancel_tasks_and_sessions()
            self.server.close()
        self.assertEqual(len(logged.records), 1)
        self.assertEqual(self.device.expired, [sid])
        self.open()
        self.assertEqual(self.client.get_task(task_id=task)['state'], 'canceled')

    def test_a_client_clock_may_be_slightly_ahead(self):
        ahead = 50 * MS
        self.client._clock = lambda: self.now + ahead
        self.client.list_tasks()
        method, request = self.last
        # A longer window keeps the nonce longer, so it allows no replay.
        self.advance(self.limits.request_ms + 49)
        self.assertEqual(self.transport(method, request)['code'], 'replay')
        self.advance(1)
        self.assertEqual(self.transport(method, request)['code'], 'expired')
        ahead += 1
        self.assertEqual(self.code(self.client.list_tasks), 'expired')


class StopTests(SafetyCase):
    def setUp(self):
        super().setUp()
        self.attempts = []

    def unconfirmed(self, action, session_id):
        self.attempts.append(session_id)
        raise ConnectionError('device disconnected')

    def test_only_none_confirms_a_stop(self):
        for index, answer in enumerate((False, True, Outcome('succeeded'), Outcome('reconciliation_required'))):
            with self.subTest(answer=answer), self.assertLogs(LOG, level='ERROR'):
                sid = self.drive(str(index))
                self.device.expire_session = lambda *args: answer
                self.assertEqual(self.client.close_session(sid)['state'], 'closing')
                self.assertEqual(self.locks(), {'base'})
                self.device.expire_session = lambda *args: None
                self.server.tick()
                self.assertEqual((self.client.get_session(sid)['state'], self.locks()), ('expired', set()))

    def test_only_none_confirms_a_reference(self):
        sid = self.drive()
        self.device.update_session = lambda *args: False
        with self.assertLogs(LOG, level='ERROR'):
            self.assertEqual(self.code(self.client.update_session, sid, REFERENCE, sequence=1), 'reference_unconfirmed')
        self.assertEqual(self.device.expired, [sid])

    def test_requests_do_not_repeat_an_unconfirmed_stop(self):
        sid = self.drive()
        self.device.expire_session = self.unconfirmed
        self.advance(100)
        with self.assertLogs(LOG, level='ERROR') as logged:
            for _ in range(5):
                self.client.read_observations(MODE)
            self.assertEqual(self.attempts, [sid])
            before = self.server._ledger.db.total_changes
            # The next tick, then after 0.1, 0.2, 0.4, 0.8, 1.6 and 2 s.
            for _ in range(100):
                self.server.tick()
                self.advance(100)
        self.assertEqual(len(self.attempts), 10)
        self.assertEqual(self.server._ledger.db.total_changes, before)
        self.assertEqual(len(logged.records), 1)

    def test_a_dead_device_costs_one_attempt_per_tick(self):
        self.device.expire_session = self.unconfirmed
        with self.assertLogs(LOG, level='ERROR'):
            sid = self.drive()
            self.client.close_session(sid)
            # A second lease that waits for its retry as well.
            self.server._ledger._leases['other'] = dict(self.server._ledger._leases[sid], id='other')
            self.attempts.clear()
            self.server.tick()
            self.assertEqual(len(self.attempts), 1)
        del self.server._ledger._leases['other']

    def test_an_operator_can_release_a_session_whose_stop_nobody_confirms(self):
        sid = self.drive()
        self.device.expire_session = self.unconfirmed
        with self.assertLogs(LOG, level='WARNING'):
            self.client.close_session(sid)
            self.server.tick()
            [item] = self.server.reservations()['items']
            self.assertEqual((item['task_id'], item['kind'], item['reason'], item['resources']),
                             (sid, 'session', 'stop_unconfirmed', ['base']))
            request = dict(request_id='r-1', task_id=sid, revision=item['revision'], reason='base stands still',
                           requested_by_uid=0, requested_monotonic_ns=self.steady)
            self.attempts.clear()
            self.server.request_release(request)
            self.server.tick()
        self.assertEqual(self.attempts, [sid], 'the evidence for the release')
        self.assertEqual(self.server.reservations()['last_release']['result'], 'released')
        self.assertEqual((self.locks(), self.client.get_session(sid)['state']), (set(), 'expired'))
        self.advance(5000)
        self.server.tick()
        self.assertEqual(self.attempts, [sid])
        self.drive('next')

    def test_a_stop_that_works_by_now_needs_no_release(self):
        sid = self.drive()
        self.device.expire_session = self.unconfirmed
        with self.assertLogs(LOG, level='ERROR'):
            self.client.close_session(sid)
            self.server.tick()
        [item] = self.server.reservations()['items']
        self.device.expire_session = lambda *args: None
        self.server.request_release(dict(request_id='r-1', task_id=sid, revision=item['revision'], reason='checked',
                                         requested_by_uid=0, requested_monotonic_ns=self.steady))
        self.server.tick()
        answer = self.server.reservations()['last_release']
        self.assertEqual((answer['result'], answer['state']), ('resolved', 'expired'))


class ReleaseTests(SafetyCase):
    def request(self, item, name):
        self.server.request_release(dict(request_id=name, task_id=item['task_id'], revision=item['revision'],
                                         reason='checked', requested_by_uid=0, requested_monotonic_ns=self.steady))

    def test_a_state_change_that_ran_again_needs_another_look(self):
        self.device.set_state = lambda *args: Outcome('reconciliation_required')
        self.device.reconcile = self.device.set_state
        accepted = self.set_mode()
        self.server.tick()
        [item] = self.server.reservations()['items']
        self.device.reconcile = lambda *args: Outcome('running')
        self.server.tick()
        self.device.reconcile = lambda *args: Outcome('reconciliation_required')
        self.server.tick()
        self.request(item, 'outdated')
        self.server.tick()
        self.assertEqual(self.server.reservations()['last_release']['error'], 'task_changed')
        self.assertEqual(self.locks(), {'cell'})
        # The revision that an App compares did not move.
        self.assertEqual(self.client.read_observations(MODE)['desired_revision'], accepted['revision'])

    def test_every_answer_is_reported_once(self):
        self.device.start = lambda *args: Outcome('reconciliation_required')
        self.device.set_state = self.device.reconcile = self.device.start
        self.submit()
        self.set_mode()
        self.server.tick()
        items = self.server.reservations()['items']
        for item, name in zip(items, ('first', 'second')):
            self.request(item, name)
        with self.assertLogs(LOG, level='WARNING'):
            self.server.tick()
            self.server.tick()  # No status in between, so the second request waits.
            self.assertEqual(self.server.reservations()['last_release']['request_id'], 'first')
            self.server.tick()
        self.assertEqual(self.server.reservations()['last_release']['request_id'], 'second')
        self.assertEqual(self.locks(), set())

    def test_an_owner_can_follow_its_task_after_the_catalog_changed(self):
        done = self.submit('done')['task_id']
        self.server.tick()
        self.server.tick()
        self.submit('open')
        self.server.tick()
        for resources in (dict(task=['arm', 'hand'], mode=['cell'], drive=['base']), dict(mode=['cell'], drive=['base'])):
            with self.subTest(resources=resources):
                self.abandon()
                self.reopen(**resources)
                task = self.client.get_task(task_id=done)
                self.assertEqual((task['state'], 'result' in task), ('succeeded', False))
                self.assertEqual([item['state'] for item in self.client.list_tasks()],
                                 ['succeeded', 'reconciliation_required'])
        self.server.tick()
        [item] = self.server.reservations()['items']
        self.request(item, 'r-1')
        with self.assertLogs(LOG, level='WARNING'):
            self.server.tick()
        ended = self.client.get_task(request_key='open')
        self.assertEqual((ended['state'], ended['error']), ('failed', 'released_by_operator'))


class LedgerFileTests(SafetyCase):
    def test_the_file_is_private_and_a_new_one_is_reported(self):
        self.server.close()
        with self.assertLogs('r2kernel.platform._ledger', level='WARNING') as logged:
            self.open('fresh')
        self.assertIn(str(self.root / 'fresh'), logged.output[0])
        self.connect().submit_task(TASK, ORDER, request_key='one')
        for path in self.root.glob('fresh*'):
            self.assertEqual(stat.S_IMODE(path.stat().st_mode), 0o600, path)
        self.server.close()
        with mock.patch('r2kernel.platform._ledger._LOG') as log:
            self.open('fresh')
        log.warning.assert_not_called()

    def test_a_file_of_another_format_is_refused(self):
        self.server.close()
        for version, origin in ((2, 'a newer SDK'), (0, 'a pre-release SDK')):
            with sqlite3.connect(self.root / 'ledger') as db:
                db.execute(f'PRAGMA user_version={version}')
            db.close()
            with self.assertRaisesRegex(PlatformError, origin):
                self.open()
        with sqlite3.connect(self.root / 'ledger') as db:
            db.execute('PRAGMA user_version=1')
        db.close()
        self.open()

    def test_ended_state_changes_and_sessions_do_not_accumulate(self):
        with mock.patch('r2kernel.platform._ledger.HISTORY', 3):
            for index in range(8):
                self.set_mode(str(index), index)
                self.client.close_session(self.drive(f'drive {index}'))
                self.server.tick()
            last = self.set_mode('7', 7)
            self.assertEqual(last['revision'], 8, 'a repeated recent request is known')
            self.assertEqual(self.code(self.set_mode, '0', 0), 'revision_conflict')
            count = self.server._ledger.db.execute('SELECT kind,count(*) FROM actions GROUP BY kind').fetchall()
            self.assertEqual([tuple(row) for row in count], [('session', 3), ('state', 3)])

    def test_reading_a_state_uses_an_index(self):
        plan = self.server._ledger.db.execute("""EXPLAIN QUERY PLAN SELECT number,state,error FROM actions
            WHERE action_id='a' AND number IS NOT NULL ORDER BY number DESC LIMIT 1""").fetchall()
        self.assertIn('actions_by_number', ' '.join(row['detail'] for row in plan))


class ClientTests(SafetyCase):
    def test_a_failed_refresh_keeps_the_known_catalog(self):
        call, self.client._call = self.client._call, raising(PlatformError('transport_error'))
        self.assertEqual(self.code(self.client.describe_catalog), 'transport_error')
        self.client._call = call
        self.assertEqual(self.submit()['state'], 'queued')

    def test_ended_sessions_do_not_accumulate(self):
        with mock.patch('r2kernel.platform.client._KNOWN_SESSIONS', 2):
            sessions = []
            for index in range(4):
                sid = self.drive(str(index))
                self.client.close_session(sid)
                sessions.append(sid)
            self.assertEqual(list(self.client._sessions), sessions[-2:])
            self.assertEqual(self.client.get_session(sessions[-1])['state'], 'closed')


del SafetyCase, PlatformCase
