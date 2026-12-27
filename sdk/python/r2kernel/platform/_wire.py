"""The platform v1 wire is always a typed Procedure, including the nested Action payload."""
from __future__ import annotations

import hashlib
import hmac
import json
from dataclasses import dataclass, field
from typing import Mapping

from r2kernel.contract.platform import load_platform_procedures
from r2kernel.interface import PreparedMessageCodec, PreparedSchemaContext
from r2kernel.spec_paths import spec_root_candidates


REQUEST = 'msg.platform.v1/Request'
REPLY = 'msg.platform.v1/Reply'
PROCEDURES = (
    'describe_catalog', 'read_observations', 'submit_task', 'list_tasks', 'get_task',
    'cancel_task', 'set_state', 'open_session', 'update_session', 'get_session', 'close_session',
)
DIRECTIONS = ('input', 'result', 'observation', 'feedback')


class PlatformError(RuntimeError):
    """A domain refusal or an ambiguous communication outcome, identified by code."""

    def __init__(self, code: str, detail: str = ''):
        super().__init__(f'{code}: {detail}' if detail else code)
        self.code = code


@dataclass(frozen=True)
class Limits:
    inner_bytes: int = 8192
    outer_bytes: int = 16384
    page_size: int = 32
    request_ms: int = 3000
    max_lease_ms: int = 1000

    def __post_init__(self):
        if min(vars(self).values()) <= 0 or self.inner_bytes >= self.outer_bytes:
            raise ValueError('Invalid platform limits')


@dataclass(frozen=True)
class Grant:
    """One externally provisioned credential. Owner remains stable across key rotation."""

    owner: str
    secret: bytes = field(repr=False)
    actions: frozenset[str]
    resources: frozenset[str]

    def __post_init__(self):
        if not self.owner or not isinstance(self.secret, bytes) or len(self.secret) < 32:
            raise ValueError('Specify an owner and at least 32 secret bytes')
        object.__setattr__(self, 'actions', frozenset(self.actions))
        object.__setattr__(self, 'resources', frozenset(self.resources))

    def permits(self, entry):
        return entry['id'] in self.actions and self.resources.issuperset(entry['resources'])


def _known_fields(graph, value):
    # R2DEF encodes declared fields positionally. Reject misspelled keys before that projection.
    if 'message' in graph and isinstance(value, Mapping):
        fields = {f['name']: f['wire'] for f in graph['fields']}
        if set(value) - fields.keys():
            raise PlatformError('invalid_argument', 'unknown field in ' + graph['message'])
        for name, item in value.items():
            _known_fields(fields[name], item)
    elif 'vector' in graph or 'fixed' in graph:
        for item in value:
            _known_fields(graph.get('vector', graph.get('element')), item)


class Wire:
    def __init__(self, entries: dict, limits: Limits, codec=None):
        self.limits = limits
        self.procedures = load_platform_procedures()
        if self.procedures.keys() != set(PROCEDURES):
            raise PlatformError('contract_mismatch', 'unsupported api.platform.v1 procedure set')
        self.codec = codec or PreparedMessageCodec(PreparedSchemaContext(spec_root_candidates()))
        self.codec.prepare_message(REQUEST)
        self.codec.prepare_message(REPLY)
        self.fingerprints = {}
        for key, entry in entries.items():
            refs = {name: self.codec.prepare_message(entry[name]).fingerprint
                    for name in DIRECTIONS if entry.get(name)}
            self.fingerprints[key] = json.dumps(refs, sort_keys=True, separators=(',', ':'))
        if codec is None:
            self.codec.seal()

    def encode(self, ref: str, value: dict) -> bytes:
        try:
            prepared = self.codec.prepare_message(ref)
            _known_fields(prepared.graph, value)
            wire = prepared.encode(value)
        except (TypeError, ValueError, OverflowError) as exc:
            raise PlatformError('invalid_argument', str(exc)) from exc
        self.check_size(ref, wire)
        return wire

    def check_size(self, ref, raw):
        limit = self.limits.outer_bytes if ref in (REQUEST, REPLY) else self.limits.inner_bytes
        if len(raw) > limit:
            raise PlatformError('payload_too_large')

    def decode(self, ref: str, raw: bytes) -> dict:
        self.check_size(ref, raw)
        try:
            value = self.codec.decode_message(ref, raw)
        except (RuntimeError, ValueError) as exc:
            raise PlatformError('invalid_argument', 'invalid R2DEF payload') from exc
        if self.encode(ref, value) != raw:
            raise PlatformError('invalid_argument', 'noncanonical R2DEF payload')
        return value

    def signature(self, secret: bytes, procedure: str, message: dict, *, reply_to: str = '') -> str:
        ref = REPLY if reply_to else REQUEST
        # A fixed-length placeholder includes the signature's space in the envelope limit.
        body = self.encode(ref, dict(message, signature='0' * 64))
        prefix = b'api.platform.v1\x00' + procedure.encode('ascii') + b'\x00'
        prefix += ref.encode('ascii') + b'\x00' + reply_to.encode('ascii') + b'\x00'
        return hmac.digest(secret, prefix + body, 'sha256').hex()

    @staticmethod
    def request_digest(procedure, request):
        """Stable across call nonces, deadlines, credential rotation and transport retries."""
        fields = {key: request[key] for key in (
            'action_id', 'definition_hash', 'revision', 'ttl_ms',
        ) if key in request}
        fields['procedure'] = procedure
        fields['payload_sha256'] = hashlib.sha256(request.get('payload', b'')).hexdigest()
        return hashlib.sha256(json.dumps(fields, sort_keys=True).encode()).hexdigest()
