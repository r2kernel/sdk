"""One bound App interface. The target ledger is pinned for this client's lifetime."""
from __future__ import annotations

import hmac
import json
import time
import uuid

from r2kernel.spec_paths import frozen_spec_sources, spec_root_candidates

from ._wire import Limits, PlatformError, REPLY, REQUEST, Wire
from .catalog import load_action

# Sessions a client can still name without their generation. Older ones have ended long ago.
_KNOWN_SESSIONS = 64


class PlatformClient:
    """Construct with a bound transport, or use from_subsystem for a managed App."""

    def __init__(self, call, *, platform_id, key_id, secret, required, optional=(),
                 limits=Limits(), ledger_id='', clock=time.time_ns, codec=None):
        if not platform_id or not key_id or not isinstance(secret, bytes) or len(secret) < 32:
            raise ValueError('Specify a platform, key ID and at least 32 secret bytes')
        self._call = call
        self._clock = clock
        self.platform_id = platform_id
        self._key_id = key_id
        self._secret = secret
        self.ledger_id = ledger_id
        self.generation = ''
        self._required = frozenset(required)
        self._entries = {name: load_action(name) for name in self._required}
        for name in optional:
            try:
                self._entries[name] = load_action(name)
            except FileNotFoundError:
                continue
        self._wire = Wire(self._entries, limits, codec)
        self._catalog = {}
        self._sessions = {}
        self.describe_catalog()

    @classmethod
    def from_subsystem(cls, subsystem, binding, *, platform_id, key_id, secret, limits=Limits(), ledger_id=''):
        """Use only the Action IDs declared by this App for the selected binding."""
        manifest = getattr(subsystem, 'subsystem_manifest', None)
        requirements = getattr(manifest, 'action_requirements', {}).get(binding)
        if requirements is None:
            raise PlatformError('contract_mismatch', f'no api.platform.v1 requirement for {binding}')
        options = dict(platform_id=platform_id, key_id=key_id, secret=secret, limits=limits, ledger_id=ledger_id)
        prepared = getattr(subsystem, '_prepared_platform_codec', None)
        if prepared:
            codec = prepared()
            options['codec'] = codec

        def call(procedure, request):
            if prepared and prepared() is not codec:
                raise PlatformError('generation_changed', 'recreate the client after subsystem initialization')
            reply = subsystem.call_bound_procedure(
                binding=binding, procedure=procedure, params=request,
                request_type=REQUEST, response_type=REPLY, timeout_ms=limits.request_ms,
            )
            if not reply.get('ok'):
                raise PlatformError('transport_error', reply.get('error_message', ''))
            return reply['result']

        if prepared:
            with frozen_spec_sources(codec.context, spec_root_candidates()):
                return cls(call, clock=subsystem.now_ns, **requirements, **options)
        return cls(call, clock=subsystem.now_ns, **requirements, **options)

    def _request(self, procedure, **fields):
        nonce = uuid.uuid4().hex
        request = dict(fields, platform_id=self.platform_id, ledger_id=self.ledger_id,
                       key_id=self._key_id, nonce=nonce,
                       deadline_ns=self._clock() + self._wire.limits.request_ms * 1_000_000)
        request['signature'] = self._wire.signature(self._secret, procedure, request)
        reply = self._call(procedure, request)
        if not isinstance(reply, dict) or not isinstance(reply.get('signature'), str):
            raise PlatformError('unauthenticated_reply')
        expected = self._wire.signature(self._secret, procedure, reply, reply_to=nonce)
        if not hmac.compare_digest(expected, reply['signature']) or reply['platform_id'] != self.platform_id:
            raise PlatformError('unauthenticated_reply')
        if self.ledger_id and reply['ledger_id'] != self.ledger_id:
            raise PlatformError('ledger_changed')
        if not reply['ok']:
            raise PlatformError(reply['code'])
        items = reply.get('items')
        fields = self._wire.procedures[procedure].item
        paged = procedure in ('describe_catalog', 'list_tasks')
        if (not isinstance(items, list) or (not paged and (len(items) != 1 or 'cursor' in reply))
                or any(not fields.accepts(item) for item in items)):
            raise PlatformError('contract_mismatch', f'invalid {procedure} response')
        if procedure == 'describe_catalog':
            self.ledger_id = reply['ledger_id']
            self.generation = reply['generation']
        return reply

    def _pages(self, procedure):
        fields = {}
        while True:
            result = self._request(procedure, **fields)
            yield from result.get('items', ())
            if not result.get('cursor'):
                return
            cursor = result['cursor']
            if (len(cursor) > 18 or not cursor.isascii() or not cursor.isdecimal()
                    or int(cursor) <= int(fields.get('cursor', '0'))):
                raise PlatformError('invalid_cursor')
            fields = {'cursor': result['cursor'], 'generation': result['generation']}

    def describe_catalog(self):
        catalog = {}  # Replaces the known one only when it is complete. A retry after a failure needs the old one.
        for item in self._pages('describe_catalog'):
            action_id = item['action_id']
            entry = self._entries.get(action_id)
            if not entry:
                continue
            if (entry['type'] != item['kind'] or entry['definition_hash'] != item['definition_hash']
                    or json.loads(item['fingerprints']) != json.loads(self._wire.fingerprints[action_id])):
                if action_id in self._required:
                    raise PlatformError('contract_mismatch', action_id)
                continue
            catalog[action_id] = dict(item)
        missing = self._required - catalog.keys()
        if missing:
            raise PlatformError('missing_required', ', '.join(sorted(missing)))
        self._catalog = catalog
        return {key: dict(item) for key, item in catalog.items()}

    def _action(self, action_id, payload=None):
        if action_id not in self._catalog:
            raise PlatformError('unsupported', action_id)
        entry = self._entries[action_id]
        fields = dict(action_id=action_id, definition_hash=entry['definition_hash'])
        if payload is not None:
            if not entry.get('input'):
                raise PlatformError('invalid_argument')
            fields['payload'] = self._wire.encode(entry['input'], payload)
        return fields

    def _snapshot(self, item):
        item = dict(item)
        entry = self._entries.get(item['action_id'])
        # A task accepted under an earlier contract still has a state, but no message to decode.
        if not entry or (entry['definition_hash'] != item.get('definition_hash')
                         and ('payload' in item or 'progress' in item)):
            raise PlatformError('contract_mismatch', item['action_id'])
        for field, direction in (('payload', 'result'), ('progress', 'feedback')):
            if field in item:
                item['result' if field == 'payload' else field] = self._wire.decode(entry[direction], item.pop(field))
        return item

    def submit_task(self, action_id, payload, *, request_key):
        reply = self._request('submit_task', request_key=request_key, **self._action(action_id, payload))
        return self._snapshot(reply['items'][0])

    def get_task(self, *, task_id=None, request_key=None):
        if bool(task_id) == bool(request_key):
            raise PlatformError('invalid_argument')
        try:
            result = self._request('get_task', **({'task_id': task_id} if task_id else {'request_key': request_key}))
        except PlatformError as exc:
            if exc.code == 'not_found':
                return None
            raise
        return self._snapshot(result['items'][0])

    def list_tasks(self):
        return [self._snapshot(item) for item in self._pages('list_tasks')
                if item['action_id'] in self._entries]

    def cancel_task(self, task_id):
        return self._snapshot(self._request('cancel_task', task_id=task_id)['items'][0])

    def read_observations(self, action_id, instance_id=''):
        reply = self._request('read_observations', instance_id=instance_id, **self._action(action_id))
        item = dict(reply['items'][0])
        item['payload'] = self._wire.decode(self._entries[action_id]['observation'], item['payload'])
        if 'sequence' in item:
            item['desired_revision'] = item.pop('sequence')
            item['desired_state'] = item.pop('state')
        return item

    def set_state(self, action_id, payload, *, request_key, revision):
        return self._request('set_state', request_key=request_key, revision=revision,
                             **self._action(action_id, payload))['items'][0]

    def open_session(self, action_id, *, request_key, ttl_ms):
        reply = self._request('open_session', request_key=request_key, ttl_ms=ttl_ms,
                              generation=self.generation, **self._action(action_id))
        return self._remember(reply)

    def _remember(self, reply):
        item = dict(reply['items'][0], generation=reply['generation'])
        self._sessions[item['session_id']] = (item['action_id'], item['generation'])
        while len(self._sessions) > _KNOWN_SESSIONS:
            del self._sessions[next(iter(self._sessions))]
        return item

    def _session_call(self, procedure, session_id, **fields):
        if session_id not in self._sessions:
            raise PlatformError('not_found')
        _, generation = self._sessions[session_id]
        reply = self._request(procedure, session_id=session_id, generation=generation, **fields)
        return dict(reply['items'][0], generation=reply['generation'])

    def get_session(self, session_id, *, generation=None):
        if generation is None:
            return self._session_call('get_session', session_id)
        return self._remember(self._request('get_session', session_id=session_id, generation=generation))

    def update_session(self, session_id, payload, *, sequence):
        if session_id not in self._sessions:
            raise PlatformError('not_found')
        action_id, _ = self._sessions[session_id]
        return self._session_call('update_session', session_id, sequence=sequence, **self._action(action_id, payload))

    def close_session(self, session_id):
        return self._session_call('close_session', session_id)
