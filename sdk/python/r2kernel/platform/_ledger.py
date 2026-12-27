"""Single-writer platform ledger. No provider call runs inside a database transaction."""
from __future__ import annotations

from contextlib import contextmanager
import heapq
import json
import logging
import os
import sqlite3
import time
import uuid

from ._wire import PlatformError

_LOG = logging.getLogger(__name__)

FORMAT = 1  # PRAGMA user_version of the file.
# Ended State changes and sessions kept per Action, to answer a repeated request key.
HISTORY = 100
# revision counts every change of a row. number is the position of a State change or
# session within its Action. For a State it is also the revision that an App compares.
SCHEMA = f"""
BEGIN;
CREATE TABLE identity (platform TEXT PRIMARY KEY, ledger TEXT NOT NULL);
CREATE TABLE actions (
    owner TEXT NOT NULL, request_key TEXT NOT NULL, request_digest TEXT NOT NULL,
    action_id TEXT NOT NULL, definition_hash TEXT NOT NULL, fingerprints TEXT NOT NULL, provider TEXT NOT NULL,
    resources TEXT NOT NULL, input BLOB NOT NULL, kind TEXT NOT NULL,
    id TEXT NOT NULL UNIQUE, state TEXT NOT NULL, revision INTEGER NOT NULL, number INTEGER,
    cancel_requested INTEGER NOT NULL DEFAULT 0, progress BLOB, result BLOB, error TEXT,
    details_expired INTEGER NOT NULL DEFAULT 0,
    sequence INTEGER DEFAULT 0, expires_ns INTEGER, ttl_ms INTEGER,
    generation TEXT NOT NULL, PRIMARY KEY(owner, request_key)
);
CREATE INDEX actions_by_owner ON actions(owner,kind);
CREATE INDEX actions_by_state ON actions(state);
CREATE INDEX actions_by_number ON actions(action_id,number);
CREATE TABLE locks (resource TEXT PRIMARY KEY, action TEXT NOT NULL);
CREATE TABLE replay_window (
    key_id TEXT NOT NULL, nonce TEXT NOT NULL, expires_ns INTEGER NOT NULL, PRIMARY KEY(key_id, nonce)
);
CREATE TABLE releases (
    action TEXT PRIMARY KEY, released_ns INTEGER NOT NULL, user TEXT NOT NULL, reason TEXT NOT NULL,
    unresolved TEXT NOT NULL
);
PRAGMA user_version={FORMAT};
COMMIT;
"""
ENDED = frozenset({'succeeded', 'failed', 'canceled', 'expired', 'closed'})


class Ledger:
    def __init__(self, path, platform_id: str, entries: dict, fingerprints: dict):
        self.generation = uuid.uuid4().hex
        self._fingerprints = dict(fingerprints)
        # Reads and generation-bound session traffic only need a local replay window.
        # Open leases and their resource reservations remain durable until a stop is confirmed.
        self._seen = set()
        self._expiry = []
        self._leases = {}
        # When an open lease or queued work ends: on the platform clock, which can be set
        # back, and on the monotonic clock, which cannot.
        self._ends = {}
        # Tasks to cancel. Counts before it is written, and also when the write fails.
        self.canceling = set()
        # Unresolved work accepted under another contract. Its stored input may not
        # match any more, so no provider sees it. Only an operator can release it.
        self.changed = set()
        self._unplaced = set()
        # Work that the previous process left in the queue, and why it does not start any more.
        self._undispatched = []
        # The revision with which each entry of unresolved() began. Later revisions of it only
        # add a reason, progress or a cancel request.
        self.unresolved_since = {}
        self.db = self._open(str(path))
        try:
            self._load(str(path), platform_id, entries)
        except BaseException:
            self.db.close()
            raise

    @staticmethod
    def _open(path):
        try:
            # Requests and results are not for every user of the host.
            os.close(os.open(path, os.O_CREAT | os.O_EXCL | os.O_RDWR, 0o600))
        except FileExistsError:
            pass
        db = sqlite3.connect(path, timeout=0, check_same_thread=False)
        db.row_factory = sqlite3.Row
        return db

    def _load(self, path, platform_id, entries):
        # One process owns a physical deployment. A second opener must not
        # misclassify another live executor's running tasks as interrupted.
        self.db.execute('PRAGMA locking_mode=EXCLUSIVE')
        self.db.execute('PRAGMA journal_mode=WAL')
        self.db.execute('PRAGMA synchronous=FULL')
        version = self.db.execute('PRAGMA user_version').fetchone()[0]
        if not self.db.execute('SELECT 1 FROM sqlite_master').fetchone():
            self.db.executescript(SCHEMA)
            _LOG.warning('New platform ledger %s: earlier request keys and reservations are not known', path)
        elif version != FORMAT:
            origin = 'a newer SDK' if version > FORMAT else 'a pre-release SDK'
            raise PlatformError('ledger_changed', f'{path} was written by {origin} (format {version}, expected '
                                f'{FORMAT}). Use that SDK, or check the devices and move the file away')
        rows = self.db.execute('SELECT * FROM identity').fetchall()
        if any(row['platform'] != platform_id for row in rows):
            raise PlatformError('ledger_changed', f'{path} belongs to another platform')
        self.id = rows[0]['ledger'] if rows else uuid.uuid4().hex
        known = {resource for entry in entries.values() for resource in entry['resources']}
        for row in self.active():
            entry = entries.get(row['action_id'])
            changed = not entry or not self.matches(row, entry) or row['provider'] != entry['provider']
            if row['state'] == 'queued':
                # Nothing reached the device, and nobody may still expect it to move.
                self._undispatched.append((row, 'contract_changed' if changed else 'interrupted'))
                continue
            if changed:
                if not known.issuperset(json.loads(row['resources'])):
                    self._unplaced.add(row['id'])
                # A stop needs no stored input. Keep trying it while a provider can stop.
                if not (row['kind'] == 'session' and entry and entry['type'] == 'session'
                        and row['provider'] == entry['provider']):
                    self.changed.add(row['id'])
                    continue
            if row['kind'] == 'session':
                self._leases[row['id']] = dict(row)

    def recover(self, platform_id):
        """Record what the end of the previous process means. The open leases are known without it."""
        with self.write():
            self.db.execute('INSERT OR IGNORE INTO identity VALUES(?,?)', (platform_id, self.id))
            for row, error in self._undispatched:
                self._end(row, 'failed', error)
            self.db.execute("""UPDATE actions SET state='reconciliation_required', revision=revision+1
                               WHERE state='running'""")
        self.unresolved_since = {row['id']: row['revision'] for row in self.active() if self.unresolved(row)}

    @contextmanager
    def write(self):
        """All or nothing. A failed commit must not leave its changes to the next one."""
        try:
            with self.db:
                yield
        except BaseException:
            if self.db.in_transaction:
                self.db.rollback()
            raise

    def active(self):
        return self.db.execute("""SELECT * FROM actions WHERE state IN
             ('queued','running','reconciliation_required','open','closing') ORDER BY rowid""").fetchall()

    def unresolved(self, row):
        """Why this work keeps its resources although nobody can say when it ends, or None. An operator can end it."""
        if row['id'] in self.changed:
            return 'contract_changed'
        if row['state'] == 'closing':
            return 'stop_unconfirmed'
        if row['state'] == 'reconciliation_required':
            return row['error'] or 'outcome_unknown'
        if row['state'] == 'running' and row['kind'] == 'state':
            return 'still_running'  # No App can cancel a State change.
        if row['state'] == 'running' and row['cancel_requested']:
            return 'cancel_unconfirmed'
        return None

    def by_id(self, action):
        return self.db.execute('SELECT * FROM actions WHERE id=?', (action,)).fetchone()

    def consume_nonce(self, request, now, until, *, durable):
        while self._expiry and self._expiry[0][0] <= now:
            self._seen.remove(heapq.heappop(self._expiry)[1])
        key = (request['key_id'], request['nonce'])
        if key in self._seen:
            raise PlatformError('replay')
        # Even a refused write (e.g. resource_busy) must stay refused if the packet
        # is replayed after a restart with the resource free.
        if durable:
            with self.write():
                self.db.execute('DELETE FROM replay_window WHERE expires_ns<=?', (now,))
                try:
                    self.db.execute('INSERT INTO replay_window VALUES(?,?,?)', (*key, until))
                except sqlite3.IntegrityError as exc:
                    raise PlatformError('replay') from exc
        self._seen.add(key)
        heapq.heappush(self._expiry, (until, key))

    def leases(self):
        return tuple(self._leases.values())

    def due(self, action, now):
        """Whether an open lease or queued work has reached its end on either clock."""
        end, monotonic_end = self._ends[action]
        return now >= end or time.monotonic_ns() >= monotonic_end

    def _set_end(self, action, now, end):
        self._ends[action] = (end, time.monotonic_ns() + end - now)

    def matches(self, row, entry):
        return (row['action_id'] == entry['id'] and row['definition_hash'] == entry['definition_hash']
                and row['fingerprints'] == self._fingerprints[entry['id']]
                and sorted(json.loads(row['resources'])) == sorted(entry['resources']))

    def get(self, owner, *, request_key=None, action=None):
        if action in self._leases:
            lease = self._leases[action]
            return lease if lease['owner'] == owner else None
        if request_key:
            row = self.db.execute('SELECT * FROM actions WHERE owner=? AND request_key=?',
                                  (owner, request_key)).fetchone()
            return self._leases.get(row['id'], row) if row else None
        return self.db.execute('SELECT * FROM actions WHERE owner=? AND id=?', (owner, action)).fetchone()

    def tasks(self, owner, cursor, limit):
        return self.db.execute("""SELECT rowid AS position,* FROM actions
            WHERE owner=? AND kind='task' AND rowid>? ORDER BY rowid LIMIT ?""",
                               (owner, cursor, limit)).fetchall()

    def latest(self, action_id):
        """The newest State change or session of an Action."""
        return self.db.execute("""SELECT number,state,error FROM actions WHERE action_id=? AND number IS NOT NULL
                                ORDER BY number DESC LIMIT 1""", (action_id,)).fetchone()

    def accept(self, entry, owner, request, digest, now):
        kind = entry['type']
        action = uuid.uuid4().hex
        if self._unplaced:
            # An update removed or renamed a resource that is still reserved. Nothing
            # tells which Actions use that device now.
            raise PlatformError('resource_busy')
        ttl = request.get('ttl_ms')
        expires = now + ttl * 1_000_000 if kind == 'session' else None
        with self.write():
            number = None
            if kind != 'task':
                latest = self.latest(entry['id'])
                number = latest['number'] + 1 if latest else 1
                if kind == 'state' and request.get('revision') != number - 1:
                    raise PlatformError('revision_conflict')
                self.db.execute(f"""DELETE FROM actions WHERE action_id=? AND number<=?
                    AND state IN ({','.join('?' * len(ENDED))})""", (entry['id'], number - HISTORY, *ENDED))
            try:
                self.db.executemany('INSERT INTO locks VALUES(?,?)',
                                    ((resource, action) for resource in entry['resources']))
            except sqlite3.IntegrityError as exc:
                raise PlatformError('resource_busy') from exc
            self.db.execute("""INSERT INTO actions(owner,request_key,request_digest,action_id,definition_hash,fingerprints,
                provider,resources,input,kind,id,state,revision,number,ttl_ms,expires_ns,generation)
                VALUES(?,?,?,?,?,?,?,?,?,?,?,?,1,?,?,?,?)""",
                (owner, request['request_key'], digest, entry['id'], entry['definition_hash'],
                 self._fingerprints[entry['id']], entry['provider'], json.dumps(entry['resources']),
                 request.get('payload', b''),
                 kind, action, 'open' if kind == 'session' else 'queued', number, ttl, expires, self.generation))
        # Work that was accepted for now must not start much later.
        self._set_end(action, now, request['deadline_ns'] if expires is None else expires)
        row = self.get(owner, action=action)
        if kind == 'session':
            self._leases[action] = dict(row)
        return row

    def transition(self, row, state, *, result=None, progress=None, error=None):
        action = row['id']
        with self.write():
            self.db.execute("""UPDATE actions SET state=?, result=?, progress=?, error=?, revision=revision+1,
                cancel_requested=MAX(cancel_requested,?) WHERE id=?""",
                (state, result, progress, error, action in self.canceling, action))
            if row['kind'] == 'session':
                self.db.execute('UPDATE actions SET sequence=?,expires_ns=? WHERE id=?',
                                (row['sequence'], row['expires_ns'], action))
            if state in ENDED:
                self.db.execute('DELETE FROM locks WHERE action=?', (action,))
        self._follow(row)
        return self.get(row['owner'], action=action)

    def _follow(self, before):
        """Bring the memory in line with a committed change. A failed commit never gets here."""
        action = before['id']
        row = self.by_id(action)
        self._ends.pop(action, None)
        if row['state'] in ENDED:
            self._leases.pop(action, None)
            for actions in (self.canceling, self.changed, self._unplaced):
                actions.discard(action)
        if not self.unresolved(row):
            self.unresolved_since.pop(action, None)
        elif row['state'] != before['state'] or action not in self.unresolved_since:
            self.unresolved_since[action] = row['revision']

    def _end(self, row, state, error):
        self.db.execute('UPDATE actions SET state=?, error=?, revision=revision+1 WHERE id=?', (state, error, row['id']))
        self.db.execute('DELETE FROM locks WHERE action=?', (row['id'],))

    def release(self, row, now, user, reason, unresolved):
        """End unresolved work on an operator's word. The record and the freed resources commit together."""
        state = 'expired' if row['kind'] == 'session' else 'failed'
        with self.write():
            self.db.execute('INSERT INTO releases VALUES(?,?,?,?,?)', (row['id'], now, user, reason, unresolved))
            self._end(row, state, 'released_by_operator')
        self._follow(row)

    def expire_task_details(self, task_id):
        # Keep the digest and identity for the whole lifetime of this ledger.
        with self.write():
            result = self.db.execute("""UPDATE actions SET input=X'', result=NULL, progress=NULL,
                error='details_expired', details_expired=1, revision=revision+1
                WHERE id=? AND kind='task' AND details_expired=0
                AND state IN ('succeeded','failed','canceled')""", (task_id,))
        return result.rowcount == 1

    def cancel(self, row):
        if row['state'] not in ENDED and not row['cancel_requested']:
            self.canceling.add(row['id'])
            with self.write():
                self.db.execute('UPDATE actions SET cancel_requested=1, revision=revision+1 WHERE id=?', (row['id'],))
                if row['state'] == 'queued':
                    self.db.execute("UPDATE actions SET state='canceled' WHERE id=?", (row['id'],))
                    self.db.execute('DELETE FROM locks WHERE action=?', (row['id'],))
            self._follow(row)
        return self.get(row['owner'], action=row['id'])

    def update_session(self, row, sequence, now, expires):
        lease = self._leases[row['id']]
        lease.update(sequence=sequence, expires_ns=expires)
        self._set_end(row['id'], now, expires)
        return lease
