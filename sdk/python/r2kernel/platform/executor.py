"""Component-side execution. Call tick() on the component's non-real-time worker."""
from __future__ import annotations

import hmac
import json
import logging
import pwd
import re
import sqlite3
import threading
import time
from collections import deque
from contextlib import contextmanager
from dataclasses import dataclass
from functools import partial
from operator import index

from ._ledger import ENDED, Ledger
from ._wire import Grant, Limits, PlatformError, PROCEDURES, REPLY, REQUEST, Wire
from .catalog import load_catalog

_LOG = logging.getLogger(__name__)


@dataclass(frozen=True)
class Outcome:
    """Provider-confirmed transition. A terminal result must be backed by physical observations."""
    state: str
    result: dict | None = None
    progress: dict | None = None
    error: str | None = None


@dataclass(frozen=True)
class Observation:
    payload: dict
    observed_ns: int
    revision: int


_PROVIDER_METHODS = {
    'task': ('start', 'inspect', 'cancel', 'reconcile'),
    'observation': ('observe',),
    'state': ('set_state', 'observe', 'reconcile'),
    'session': ('update_session', 'expire_session', 'observe'),
}
_ACCEPT = {'submit_task': 'task', 'set_state': 'state', 'open_session': 'session'}
# These name one item and only read it or stop it, so a late or repeated one cannot start a
# motion. An App must be able to stop its own work also while the clock is not synchronized.
_WITHOUT_SYNC = frozenset({'get_task', 'cancel_task', 'get_session', 'close_session'})
# How far a client's clock may be ahead. Two synchronized clocks differ by a few milliseconds
# at most: each process takes a new offset every 5 s, and a slewed clock moves 2.5 ms in that
# time. A nonce is kept until the deadline passes, so the longer window allows no replay.
_CLOCK_TOLERANCE_NS = 50_000_000
# The first retry of an unconfirmed stop is the next tick. Then the pause doubles between these
# limits, because every attempt can block the executor for a provider timeout.
_STOP_RETRY_NS = (100_000_000, 2_000_000_000)
# An operator who saw no answer must be able to rely on it: an older request ends unused.
_RELEASE_VALID_NS = 10_000_000_000


def _user_name(uid):
    try:
        return f'{pwd.getpwuid(uid).pw_name} (uid {uid})'
    except KeyError:
        return f'uid {uid}'


class PlatformExecutor:
    """Providers must return promptly, enforce reference expiry locally and never replay an uncertain effect.

    update_session and expire_session return None. An exception or any other
    value means that the device did not confirm. cancel stops the device also
    when the outcome is unknown and for a task from before a restart, and it
    can be repeated. A provider may call cancel_tasks_and_sessions, but not
    tick or close.
    """

    def __init__(self, catalog, providers, ledger_path, *, platform_id: str, grants: dict[str, Grant],
                 limits=Limits(), clock=time.time_ns, synchronized=lambda: True, approve=None, codec=None):
        self._entries = load_catalog(catalog)
        self._providers = {}
        for name, entry in self._entries.items():
            provider = providers.get(entry['provider'])
            for method in _PROVIDER_METHODS[entry['type']]:
                if not callable(getattr(provider, method, None)):
                    raise ValueError(f'{name} requires a provider implementing {method}')
            self._providers[name] = provider
        if not platform_id or not grants or not all(grants):
            raise ValueError('Platform and application grants are required')
        self._grants = dict(grants)
        if len({grant.secret for grant in grants.values()}) != len(grants):
            raise ValueError('Each key ID requires an independent secret')
        self._approve = approve
        self._clock = clock
        self._synchronized = synchronized
        self._guard = threading.RLock()
        self.platform_id = platform_id
        self._wire = Wire(self._entries, limits, codec)
        self._closed = False
        self._calling = set()  # Work with a provider call in progress on this thread.
        self._outcomes = {}  # Final answers that are not in the ledger yet. A provider may forget them.
        self._logged = {}  # The kinds of provider errors that the log already has, for each piece of work.
        self._failure = None  # The first error of a step. Raised when every device had its turn.
        self._clock_failed = False
        self._release_requests = deque(maxlen=16)
        self._last_release = None
        self._reservations = None
        self._status = None  # The reservations that the last status carried.
        self._reported_changes = -1
        self._ledger = Ledger(ledger_path, platform_id, self._entries, self._wire.fingerprints)
        self.ledger_id = self._ledger.id
        self.generation = self._ledger.generation
        try:
            with self._guard:
                # The leases of an earlier process end also when the ledger cannot be written.
                self._attempt(self._ledger.recover, platform_id)
                self._end_leases(every=True)
                self._report_reservations()
                self._raise_failure()
        except BaseException:
            self._ledger.db.close()
            raise

    def register(self, subsystem):
        """Register before Ready. Run the normal SDK Procedure server after initialization."""
        manifest = getattr(subsystem, 'subsystem_manifest', None)
        if manifest is not None and manifest.platform_catalog != self._entries:
            raise PlatformError('contract_mismatch', 'provider catalog changed after deployment validation')
        prepared = getattr(subsystem, '_prepared_platform_codec', None)
        if prepared:
            wire = Wire(self._entries, self._wire.limits, prepared())
            if wire.fingerprints != self._wire.fingerprints:
                raise PlatformError('contract_mismatch', 'prepared payload types differ from the ledger')
            self._wire = wire
        for name in PROCEDURES:
            subsystem.register_typed_procedure(name, partial(self.handle, name),
                                               request_type=REQUEST, response_type=REPLY)
        attach = getattr(subsystem, '_attach_platform_executor', None)
        if attach:
            attach(self)

    def close(self) -> None:
        """Take one last stop step, then release the ledger. Nothing repeats an unconfirmed stop after it."""
        with self._guard:
            if self._closed:
                return
            self._refuse_from_provider('close')
            if not self._stop_everything():
                _LOG.warning('Platform %s closes before every device has confirmed its stop', self.platform_id)
            self._closed = True
            self._reservations = None
            self._ledger.db.close()
            self._raise_failure()

    def __enter__(self):
        return self

    def __exit__(self, *_):
        self.close()

    def _refuse_from_provider(self, method):
        if self._calling:
            raise RuntimeError(f'A provider must not call {method}()')

    def _raise_failure(self):
        failure, self._failure = self._failure, None
        if failure is not None:
            raise failure

    def _attempt(self, step, *args):
        """One step for one item. Its error waits until the other devices had their turn."""
        try:
            step(*args)
        except Exception as exc:
            self._failure = self._failure or exc

    @contextmanager
    def _in_provider(self, action):
        self._calling.add(action)
        try:
            yield
        finally:
            self._calling.discard(action)

    def _time(self):
        """The platform time, and whether it can be trusted. A clock that fails cannot."""
        try:
            now, synchronized = self._clock(), bool(self._synchronized())
        except Exception:
            if not self._clock_failed:
                _LOG.exception('Platform clock failed, treated as not synchronized')
            self._clock_failed = True
            return time.time_ns(), False
        self._clock_failed = False
        return now, synchronized

    def handle(self, procedure, request):
        """Verify the complete typed body and endpoint before parsing any nested message."""
        with self._guard:
            grant = self._grants.get(request.get('key_id'))
            if (not grant or procedure not in self._wire.procedures
                    or not re.fullmatch('[0-9a-f]{32}', request.get('nonce', ''))
                    or not re.fullmatch('[0-9a-f]{64}', request.get('signature', ''))
                    or not hmac.compare_digest(self._wire.signature(grant.secret, procedure, request),
                                               request['signature'])):
                # No authenticated caller to whom a signed application reply could be addressed.
                raise PlatformError('unauthenticated')
            reply = dict(platform_id=self.platform_id, ledger_id=self.ledger_id, generation=self.generation)
            try:
                if self._closed:
                    raise PlatformError('unavailable')
                self._end_leases()
                now, synchronized = self._time()
                window = self._wire.limits.request_ms * 1_000_000
                until = request['deadline_ns']
                if not synchronized and procedure in _WITHOUT_SYNC:
                    until = now + window  # Clocks that disagree cannot judge the deadline.
                elif not synchronized or not 0 < until - now <= window + _CLOCK_TOLERANCE_NS:
                    raise PlatformError('expired')
                if request['platform_id'] != self.platform_id:
                    raise PlatformError('permission_denied')
                if request['ledger_id'] != self.ledger_id and (procedure != 'describe_catalog' or request['ledger_id']):
                    raise PlatformError('ledger_changed')
                if not self._wire.procedures[procedure].request.accepts(request):
                    raise PlatformError('invalid_argument')
                if 'generation' in request and request['generation'] != self.generation:
                    raise PlatformError('generation_changed')
                # A cancel must reach the device also when the ledger cannot be written. Its
                # replay names a task that its owner has already asked to cancel.
                self._ledger.consume_nonce(request, now, until, durable=procedure in ('submit_task', 'set_state'))
                if procedure in ('describe_catalog', 'list_tasks'):
                    reply.update(self._page(procedure, request, grant))
                else:
                    reply['items'] = [self._dispatch(procedure, request, grant)]
                reply.update(ok=True, code='ok')
            except PlatformError as exc:
                reply.update(ok=False, code=exc.code)
            except sqlite3.Error as exc:
                self._failure = self._failure or exc  # The next tick() tells the component.
                reply.update(ok=False, code='unavailable')
            reply['signature'] = self._wire.signature(grant.secret, procedure, reply, reply_to=request['nonce'])
            return reply

    def _page(self, procedure, request, grant):
        raw = request.get('cursor', '0')
        if not re.fullmatch(r'[0-9]{1,18}', raw):
            raise PlatformError('invalid_cursor')
        cursor = int(raw)
        limit = self._wire.limits.page_size
        if procedure == 'describe_catalog':
            entries = [entry for entry in self._entries.values() if grant.permits(entry)]
            rows = ((idx, dict(action_id=entry['id'], kind=entry['type'],
                              definition_hash=entry['definition_hash'], fingerprints=self._wire.fingerprints[entry['id']]))
                    for idx, entry in enumerate(entries[cursor:cursor + limit + 1], start=cursor+1))
        else:
            rows = ((row['position'], self._snapshot(row) if self._visible(row, grant) else None)
                    for row in self._ledger.tasks(grant.owner, cursor, limit+1))
        items = []
        for scanned, (position, item) in enumerate(rows):
            if scanned == limit:
                return dict(items=items, cursor=str(cursor))
            if item is not None:
                try:
                    self._wire.encode(REPLY, dict(signature='0'*64, platform_id=self.platform_id,
                        generation=self.generation, ledger_id=self.ledger_id, ok=True, code='ok',
                        cursor=str(position), items=items + [item]))
                except PlatformError as exc:
                    if exc.code != 'payload_too_large' or not items:
                        raise
                    return dict(items=items, cursor=str(cursor))
                items.append(item)
            cursor = position
        return dict(items=items)

    def _visible(self, row, grant):
        """An owner can follow its work also after the catalog has changed, but not without a grant."""
        entry = self._entries.get(row['action_id'])
        return row['action_id'] in grant.actions and (not entry or grant.permits(entry))

    def _snapshot(self, row):
        item = dict(action_id=row['action_id'], definition_hash=row['definition_hash'],
                    request_key=row['request_key'], state=row['state'])
        if row['kind'] == 'session':
            return dict(item, session_id=row['id'], sequence=row['sequence'], expires_ns=row['expires_ns'])
        if row['kind'] == 'state':
            return dict(item, state='accepted', revision=row['number'])
        item.update(task_id=row['id'], revision=row['revision'], cancel_requested=bool(row['cancel_requested']))
        entry = self._entries.get(row['action_id'])
        if entry and self._ledger.matches(row, entry):  # Else nobody can decode the stored messages.
            for key, col in (('payload', 'result'), ('progress', 'progress')):
                if row[col] is not None:
                    item[key] = row[col]
        if row['error'] is not None:
            item['error'] = row['error']
        return item

    def _dispatch(self, procedure, req, grant):
        if procedure in ('get_task', 'cancel_task'):
            if bool(req.get('task_id')) == bool(req.get('request_key')):
                raise PlatformError('invalid_argument')
            row = self._ledger.get(grant.owner, action=req.get('task_id'), request_key=req.get('request_key'))
            if not row or row['kind'] != 'task':
                raise PlatformError('not_found')
            if not self._visible(row, grant):
                raise PlatformError('permission_denied')
            return self._snapshot(self._ledger.cancel(row) if procedure == 'cancel_task' else row)
        if procedure in ('close_session', 'get_session', 'update_session'):
            return self._session(procedure, req, grant)
        name = req.get('action_id')
        entry = self._entries.get(name)
        if not entry or not grant.permits(entry):
            raise PlatformError('permission_denied')
        if entry['definition_hash'] != req.get('definition_hash'):
            raise PlatformError('contract_mismatch')
        if procedure == 'read_observations':
            if 'observation' not in entry:
                raise PlatformError('unsupported')
            try:
                reading = self._providers[name].observe(name, req.get('instance_id', ''))
            except PlatformError:
                raise
            except Exception as exc:
                _LOG.exception('Provider observation unavailable for %s', name)
                raise PlatformError('observation_unavailable') from exc
            try:
                item = dict(action_id=name, observed_ns=index(reading.observed_ns), revision=index(reading.revision),
                            payload=self._wire.encode(entry['observation'], reading.payload))
            except Exception as exc:
                if getattr(exc, 'code', None) == 'payload_too_large':
                    raise
                _LOG.exception('Provider returned an invalid observation for %s', name)
                raise PlatformError('observation_unavailable') from exc
            if entry['type'] == 'state':
                latest = self._ledger.latest(name)
                item.update(sequence=latest['number'] if latest else 0,
                            state=latest['state'] if latest else 'unset')
                if latest and latest['error']:
                    item['error'] = latest['error']
            return item
        if _ACCEPT[procedure] != entry['type']:
            raise PlatformError('unsupported')
        if not req.get('request_key') or len(req['request_key'].encode()) > 256:
            raise PlatformError('invalid_argument')
        digest = self._wire.request_digest(procedure, req)
        prior = self._ledger.get(grant.owner, request_key=req['request_key'])
        if prior:
            if prior['request_digest'] != digest:
                raise PlatformError('request_conflict')
            if entry['type'] == 'session' and prior['generation'] != self.generation:
                raise PlatformError('generation_changed')
            return self._snapshot(prior)
        if procedure == 'open_session':
            if not 0 < req.get('ttl_ms', 0) <= self._wire.limits.max_lease_ms:
                raise PlatformError('invalid_argument')
            payload = {'ttl_ms': req['ttl_ms']}
        else:
            payload = self._wire.decode(entry['input'], req.get('payload', b''))
        if self._approve is not None:
            if not self._approve(grant.owner, name, req['request_key'], payload):
                raise PlatformError('permission_denied')
        elif entry['effect'] == 'irreversible':
            raise PlatformError('approval_required')
        now, synchronized = self._time()  # The approval may have taken a while.
        if now >= req['deadline_ns'] or not synchronized:
            raise PlatformError('expired')
        return self._snapshot(self._ledger.accept(entry, grant.owner, req, digest, now))

    def _end_leases(self, every=False):
        """Stop each device whose lease has ended, once. Only tick() repeats an unconfirmed stop."""
        now, synchronized = self._time()
        for lease in self._ledger.leases():
            if every or lease['state'] == 'open' and (not synchronized or self._ledger.due(lease['id'], now)):
                self._attempt(self._stop, lease, 'expired')

    def _retry_stop(self):
        """One attempt per tick, so that several dead devices do not add up their timeouts."""
        waiting = [lease for lease in self._ledger.leases() if lease['state'] == 'closing']
        lease = min(waiting, key=lambda lease: lease.get('retry_ns', 0), default=None)
        if lease and lease.get('retry_ns', 0) <= time.monotonic_ns():
            self._attempt(self._stop, lease, 'expired')

    def _stop(self, lease, final):
        """The device first, then the ledger. The resources stay reserved until both have succeeded."""
        action = lease['id']
        first = 'retry_ns' not in lease
        lease['state'] = 'closing'  # No further reference, also when the write fails.
        if action in self._calling:
            return  # That call sees the state when it returns.
        pause = lease.get('pause_ns', 0)
        confirmed = False
        with self._in_provider(action):
            try:
                answer = self._providers[lease['action_id']].expire_session(lease['action_id'], action)
                if answer is not None:
                    raise TypeError(f'expire_session must return None, found {answer!r}')
                confirmed = True
            except Exception:
                if first:
                    _LOG.exception('Session stop not confirmed for %s', action)
            finally:
                shortest, longest = _STOP_RETRY_NS
                lease.update(retry_ns=time.monotonic_ns() + pause, pause_ns=min(max(2 * pause, shortest), longest))
        if confirmed:
            self._ledger.transition(lease, final)
        elif self._ledger.by_id(action)['state'] != 'closing':
            self._ledger.transition(lease, 'closing')

    def _session(self, procedure, req, grant):
        row = self._ledger.get(grant.owner, action=req.get('session_id'))
        if not row or row['kind'] != 'session' or row['generation'] != self.generation:
            raise PlatformError('not_found')
        if not self._visible(row, grant):
            raise PlatformError('permission_denied')
        if procedure == 'get_session':
            return self._snapshot(row)
        if procedure == 'close_session':
            if row['state'] == 'open':
                self._attempt(self._stop, row, 'closed')
            return self._snapshot(self._ledger.get(grant.owner, action=row['id']))
        if row['state'] != 'open' or req.get('sequence', 0) <= row['sequence']:
            raise PlatformError('stale_reference')
        name = row['action_id']
        entry = self._entries[name]
        if req.get('action_id') != name or req.get('definition_hash') != entry['definition_hash']:
            raise PlatformError('contract_mismatch')
        payload = self._wire.decode(entry['input'], req.get('payload', b''))
        now, synchronized = self._time()
        expires = min(req['deadline_ns'], now + row['ttl_ms'] * 1_000_000)
        if not synchronized or now >= min(expires, row['expires_ns']):
            raise PlatformError('stale_reference')
        lease = self._ledger.update_session(row, req['sequence'], now, expires)
        with self._in_provider(lease['id']):
            try:
                answer = self._providers[name].update_session(name, lease['id'], payload, lease['sequence'], expires)
                if answer is not None:
                    raise TypeError(f'update_session must return None, found {answer!r}')
                confirmed = lease['state'] == 'open'  # The provider may have stopped everything.
            except Exception:
                _LOG.exception('Session reference not confirmed for %s', lease['id'])
                confirmed = False
        if not confirmed:
            self._attempt(self._stop, lease, 'expired')
            raise PlatformError('reference_unconfirmed')
        return self._snapshot(lease)

    def cancel_tasks_and_sessions(self) -> bool:
        """Stop admission at the server first. Request cancellation and take one stop step.

        True when every task and session has ended. Otherwise a device has not
        confirmed its stop: call this again, or keep calling tick(), which
        repeats the stop. Queued tasks cannot be dispatched on resume. Desired
        state revisions are independent of tasks and sessions. Every device gets
        its stop, also when the ledger cannot be written. The error follows then.
        """
        with self._guard:
            if self._closed:
                raise PlatformError('unavailable')
            confirmed = self._stop_everything()
            self._report_reservations()
            self._raise_failure()
            return confirmed

    def _stop_everything(self):
        self._end_leases(every=True)
        for row in self._ledger.active():
            if row['kind'] == 'task':
                self._attempt(self._cancel, row)
        return all(row['kind'] == 'state' for row in self._ledger.active())

    def _cancel(self, row):
        self._ledger.canceling.add(row['id'])
        try:
            if row['state'] != 'queued' and row['id'] not in self._ledger.changed:
                self._advance(row['id'])
        finally:
            self._ledger.cancel(self._ledger.by_id(row['id']))

    def expire_task_details(self, task_id: str) -> bool:
        """Explicit local retention operation. Never forget a request key or an active effect."""
        with self._guard:
            if self._closed:
                raise PlatformError('unavailable')
            return self._ledger.expire_task_details(task_id)

    def tick(self):
        """One bounded step per active task. Only the first step may dispatch a new effect."""
        with self._guard:
            if self._closed:
                raise PlatformError('unavailable')
            self._refuse_from_provider('tick')
            self._retry_stop()
            self._end_leases()
            # Control keeps one answer, so the next request waits until a status has carried the last one.
            if self._release_requests and (
                    self._last_release is None or (self._status or {}).get('last_release') is self._last_release):
                self._attempt(self._release, self._release_requests.popleft())
            for row in self._ledger.active():
                if row['kind'] != 'session' and row['id'] not in self._ledger.changed:
                    self._attempt(self._advance, row['id'])
            self._report_reservations()
            self._raise_failure()

    def reservations(self) -> dict | None:
        """Work that keeps resources without a known end, and the answer to the last release.

        Part of the status that the subsystem sends to Control. Never waits for a provider.
        """
        self._status = status = self._reservations
        return status

    def request_release(self, request: dict) -> None:
        """Queue one operator request that Control has authorized. The next tick works on it."""
        fields = {'request_id': str, 'task_id': str, 'reason': str, 'revision': int, 'requested_by_uid': int,
                  'requested_monotonic_ns': int}
        if any(type(request.get(name)) is not kind for name, kind in fields.items()):
            raise PlatformError('invalid_argument', 'malformed release request')
        self._release_requests.append({name: request[name] for name in fields})

    def _report_reservations(self):
        changes = self._ledger.db.total_changes
        if changes == self._reported_changes:
            return
        items = [dict(task_id=row['id'], action_id=row['action_id'], kind=row['kind'], state=row['state'],
                      revision=row['revision'], resources=json.loads(row['resources']), reason=reason)
                 for row in self._ledger.active() if (reason := self._ledger.unresolved(row))]
        self._reservations = dict(items=items, last_release=self._last_release)
        self._reported_changes = changes

    def _release(self, request):
        answer = dict(result='refused', error='unavailable')  # Stays when the ledger cannot be written.
        try:
            row = self._ledger.by_id(request['task_id'])
            # Counted from Control's request, not from its arrival: this process may have been suspended.
            if not 0 <= time.monotonic_ns() - request['requested_monotonic_ns'] <= _RELEASE_VALID_NS:
                answer = dict(result='refused', error='expired')
            elif not row:
                answer = dict(result='refused', error='not_found')
            else:
                answer = self._resolve(row, request)
        finally:
            self._last_release = dict(answer, request_id=request['request_id'], task_id=request['task_id'])
            self._reported_changes = -1

    def _resolve(self, row, request):
        action = row['id']
        if self._ledger.unresolved(row):
            if not self._ledger.unresolved_since[action] <= request['revision'] <= row['revision']:
                # The work has gone on since the operator saw it, so the check is outdated.
                return dict(result='refused', error='task_changed')
            if action not in self._ledger.changed:
                # Evidence comes first. The provider may know the outcome by now.
                if row['kind'] == 'session':
                    self._stop(self._ledger.get(row['owner'], action=action), 'expired')
                else:
                    self._advance(action)
                row = self._ledger.by_id(action)
            unresolved = self._ledger.unresolved(row)
            if unresolved:
                user = _user_name(request['requested_by_uid'])
                self._ledger.release(row, self._time()[0], user, request['reason'], unresolved)
                _LOG.warning('%s released %s %s of %s (%s), reason: %r', user, row['kind'], action,
                             row['action_id'], unresolved, request['reason'])
                return dict(result='released')
        if row['state'] in ENDED:
            return dict(result='resolved', state=row['state'])
        return dict(result='refused', error='task_running')

    def _advance(self, action):
        """One provider step for a task or a State change."""
        row = self._ledger.by_id(action)
        # A provider call for other work may have ended it. A provider may also ask to cancel its own work.
        if row['state'] in ENDED or action in self._calling:
            return
        name = row['action_id']
        entry, provider = self._entries[name], self._providers[name]
        cancel = row['cancel_requested'] or action in self._ledger.canceling
        if row['state'] == 'queued':
            now, synchronized = self._time()
            if cancel:
                self._ledger.cancel(row)
                return
            if self._ledger.due(action, now):
                # The App asked for it now, not for some later time.
                self._ledger.transition(row, 'failed', error='expired')
                return
            if not synchronized:
                return
            # The commit precedes dispatch, even if the provider process disappears mid-call.
            row = self._ledger.transition(row, 'running')
            methods = [provider.start if row['kind'] == 'task' else provider.set_state]
        elif row['kind'] == 'state':
            methods = [provider.reconcile]
        elif cancel:
            # The stop goes first, whatever is known about the task. Evidence is only for what it leaves open.
            methods = [provider.cancel, provider.reconcile]
        else:
            methods = [provider.reconcile if row['state'] == 'reconciliation_required' else provider.inspect]
        found = self._outcomes.get(action)
        if not found:
            for method in methods:
                found = self._ask(method, row, entry)
                if found[0] != 'reconciliation_required':
                    break
            if found[0] in ENDED:
                self._outcomes[action] = found
        # Not again on every tick. Each transition is a durable write and a new revision.
        if found != (row['state'], row['result'], row['progress'], row['error']):
            self._ledger.transition(row, found[0], result=found[1], progress=found[2], error=found[3])
        if found[0] in ENDED:
            for memory in (self._outcomes, self._logged):
                memory.pop(action, None)

    def _ask(self, method, row, entry):
        """The provider's answer as the ledger keeps it. A failed call leaves the outcome unknown."""
        with self._in_provider(row['id']):
            try:
                outcome = method(row['action_id'], row['id'], self._wire.decode(entry['input'], row['input']))
                if outcome.state not in ('running','succeeded','failed','canceled','reconciliation_required'):
                    raise ValueError('Unknown provider response')
                result = progress = None
                if (outcome.state == 'succeeded' and row['kind'] == 'task') or outcome.result is not None:
                    result = self._wire.encode(entry['result'], outcome.result)
                if outcome.progress is not None and outcome.state == 'running':
                    progress = self._wire.encode(entry['feedback'], outcome.progress)
                if outcome.error is not None and (not isinstance(outcome.error, str) or len(outcome.error.encode()) > 256):
                    raise ValueError('Invalid error code')
                return outcome.state, result, progress, outcome.error
            except Exception as exc:
                logged = self._logged.setdefault(row['id'], set())
                if type(exc) not in logged:  # The next tick may fail the same way.
                    logged.add(type(exc))
                    _LOG.exception('Provider call failed for %s', row['id'])
                return 'reconciliation_required', None, None, 'provider_uncertain'
