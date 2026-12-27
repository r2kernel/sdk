"""After a restart of Control, a subscriber gets a new lock for the same slots. Every Event must arrive once."""
from __future__ import annotations

import mmap
import tempfile
import threading
import time
import unittest
from collections import defaultdict
from types import SimpleNamespace

from r2kernel.core import _keywords as KW
from r2kernel.core.event_client import EventClient
from r2kernel.core.topic_buffer import _NamedShmAccess, _PyTopicBufferPool
from r2kernel.helper.logger import coerce_logger

KEY = ("topic", "app")


class _Locks:
    """Named locks. ``create`` with a used name makes another lock, as Control does after its restart."""

    def __init__(self) -> None:
        self.named: dict[str, threading.Semaphore] = {}
        self.posts: dict[int, int] = defaultdict(int)

    def create(self, name: str) -> threading.Semaphore:
        self.named[name] = threading.Semaphore(0)
        return self.named[name]

    def open(self, name: str) -> threading.Semaphore | None:
        return self.named.get(name)

    def wait(self, handle, timeout_s=None) -> bool:
        return handle.acquire(timeout=min(timeout_s, 0.05))

    def release(self, handle) -> None:
        self.posts[id(handle)] += 1
        handle.release()

    def close(self, handle) -> None:
        pass


def _bare_client(locks: _Locks) -> EventClient:
    client = object.__new__(EventClient)
    client._logger = coerce_logger(None, default_name="event-new-lock-test")
    client._lock_backend = locks
    client._startup_barrier_cv = threading.Condition()
    client._publish_topic_generations = {}
    client._publish_slots = {}
    client._publish_locks = {}
    return client


class PythonModeSubscriberTests(unittest.TestCase):
    depth = 4

    def setUp(self) -> None:
        self.pool = self._local_buffer(slot_size=128, slot_count=8)
        self.locks = _Locks()
        self.lock = self.locks.create("/lock")
        self.received: list[bytes] = []
        client = self.client = _bare_client(self.locks)
        client._core_mode = "python"
        client._buffer_pool = self.pool
        client._notify_stop = threading.Event()
        client._topic_handlers = {"topic": lambda payload, *_: self.received.append(payload)}
        client._subscribe_slots = {}
        client._subscribe_topic_generations = {}
        client._subscribe_seen = {}
        client._subscription_threads = {}
        client._now_ns = time.time_ns
        self.addCleanup(self._stop)

    def _local_buffer(self, slot_size: int, slot_count: int) -> _PyTopicBufferPool:
        # Real slots and locks, but in a private file instead of named shared memory.
        size = slot_size * slot_count
        storage = tempfile.TemporaryFile()
        storage.truncate(size)
        mapping = mmap.mmap(storage.fileno(), size)
        self.addCleanup(storage.close)
        self.addCleanup(mapping.close)
        pool = object.__new__(_PyTopicBufferPool)
        pool.slot_size, pool.slot_count, pool.buffer_size = slot_size, slot_count, size
        pool._shm = SimpleNamespace(_fd=storage.fileno(), buf=mapping)
        pool._access = _NamedShmAccess(storage.fileno(), slot_size, slot_count)
        return pool

    def _stop(self) -> None:
        self.client._notify_stop.set()
        for thread in self.client._subscription_threads.values():
            thread.join(2)

    def offer(self, replay_existing: bool) -> None:
        self.client._add_event_subscription("topic", "app", 0, self.client._topic_handlers["topic"], "/lock",
                                            queue_depth=self.depth, replay_existing=replay_existing)

    def write(self, generation: int, value: bytes) -> None:
        self.pool.publish(generation % self.depth, value, generation, 1, time.time_ns())

    def send(self, generation: int, value: bytes) -> None:
        self.write(generation, value)
        self.lock.release()

    def expect(self, values: list[bytes]) -> None:
        deadline = time.monotonic() + 2
        while len(self.received) < len(values) and time.monotonic() < deadline:
            time.sleep(0.005)
        time.sleep(0.08)
        self.assertEqual(self.received, values)

    def test_a_new_lock_of_the_same_name_delivers_every_event_once(self) -> None:
        for replay_existing in (True, False):
            with self.subTest(replay_existing=replay_existing):
                self.setUp()
                self.offer(True)
                for generation in range(6):
                    self.send(generation, b"%d" % generation)
                    self.expect([b"%d" % value for value in range(generation + 1)])
                old = self.lock
                self.lock = self.locks.create("/lock")
                self.write(6, b"6")  # Announced on the old lock only.
                self.offer(replay_existing)
                old.release()
                self.expect([b"%d" % value for value in range(7)])
                self.send(7, b"7")
                self.expect([b"%d" % value for value in range(8)])

    def test_events_before_the_publisher_knows_the_new_lock_are_read_without_a_wake_up(self) -> None:
        self.offer(True)
        self.send(0, b"0")
        self.expect([b"0"])
        self.lock = self.locks.create("/lock")
        self.offer(False)
        for generation in range(1, 9):
            self.write(generation, b"%d" % generation)
            self.expect([b"%d" % value for value in range(generation + 1)])
        self.send(9, b"9")  # The first wake-up ends the reads without one.
        self.expect([b"%d" % value for value in range(10)])
        self.write(10, b"10")
        self.expect([b"%d" % value for value in range(10)])
        self.lock.release()
        self.expect([b"%d" % value for value in range(11)])

    def test_without_a_wake_up_the_slots_are_not_read_for_long(self) -> None:
        # Control can give the slots of a publisher that left to another topic after 2 seconds.
        self.offer(True)
        self.send(0, b"0")
        self.expect([b"0"])
        self.lock = self.locks.create("/lock")
        self.offer(True)
        time.sleep(1.8)
        self.write(1, b"1")
        self.expect([b"0"])
        self.lock.release()
        self.expect([b"0", b"1"])

    def test_without_its_lock_the_reader_waits_for_the_next_offer(self) -> None:
        self.offer(True)
        self.send(0, b"0")
        self.expect([b"0"])
        del self.locks.named["/lock"]
        self.offer(True)
        time.sleep(0.2)
        self.write(1, b"1")
        self.expect([b"0"])
        self.lock = self.locks.create("/lock")
        self.offer(True)
        self.expect([b"0", b"1"])

    def test_a_publisher_that_begins_again_is_read_from_its_first_event(self) -> None:
        self.offer(True)
        for generation in range(3):
            self.send(generation, b"old")
        self.expect([b"old"] * 3)
        self.lock = self.locks.create("/lock")
        for generation in range(4):
            self.write(generation, b"new")
        self.offer(False)
        self.expect([b"old"] * 3 + [b"new"] * 4)

    def test_a_late_subscriber_never_gets_the_events_before_it(self) -> None:
        for generation in range(3):
            self.write(generation, b"before")
        self.offer(False)
        self.expect([])
        self.lock = self.locks.create("/lock")
        self.offer(True)
        self.expect([])
        self.send(3, b"after")
        self.expect([b"after"])


class PublisherTests(unittest.TestCase):
    """The subscriber may have read the slots before the publisher knows its new lock."""

    def test_a_new_lock_is_woken_only_after_the_first_event(self) -> None:
        notice = {KW.COMMAND: KW.NOTIFY_SUBSCRIBER, KW.TOPIC_NAME: "topic", KW.SUBSYSTEM_NAME: "sub",
                  KW.LOCK_NAME: "/lock"}
        for published, posts in ((0, 0), (3, 1)):
            with self.subTest(published=published):
                locks = _Locks()
                lock = locks.create("/lock")
                client = _bare_client(locks)
                client._publish_topic_generations["topic"] = published
                client._process_notify_message(notice)
                self.assertEqual(locks.posts[id(lock)], posts)

    def test_a_repeated_publication_wakes_the_locks_of_its_reply(self) -> None:
        for published, posts in ((0, 0), (3, 1)):
            with self.subTest(published=published):
                locks = _Locks()
                lock = locks.create("/lock")
                client = _bare_client(locks)
                client._publish_topic_generations["topic"] = published
                client._publish_queue_depths, client._publish_entry_slot_counts = {}, {}
                client._topic_max_sizes, client._publish_requests = {}, {}
                client._startup_request_timeout_s = client._startup_retry_delay_s = 0
                client._session_id = "session"
                client._apply_startup_barrier_config = lambda _response: None
                client._exchange_control_request = lambda *_args, **_kwargs: {
                    KW.PUBLISH_SLOT_INDEX: 0, KW.QUEUE_DEPTH: 4, KW.ENTRY_SLOT_COUNT: 1,
                    KW.SUBSCRIBERS: [{"subscriber": "sub", KW.LOCK_NAME: "/lock"}]}
                client._request_publish_slots("app", "topic", 16, "event", 5, 4, retries=0)
                self.assertEqual(locks.posts[id(lock)], posts)

    def test_a_subscriber_that_joins_during_the_request_is_kept(self) -> None:
        locks = _Locks()
        gone, joined = locks.create("/gone"), locks.create("/joined")
        client = _bare_client(locks)
        client._publish_locks["topic"] = {"gone": gone}
        client._publish_queue_depths, client._publish_entry_slot_counts = {}, {}
        client._topic_max_sizes, client._publish_requests = {}, {}
        client._startup_request_timeout_s = client._startup_retry_delay_s = 0
        client._session_id = "session"
        client._apply_startup_barrier_config = lambda _response: None

        def reply(*_args, **_kwargs):
            client._process_notify_message({KW.COMMAND: KW.NOTIFY_SUBSCRIBER, KW.TOPIC_NAME: "topic",
                                            KW.SUBSYSTEM_NAME: "sub", KW.LOCK_NAME: "/joined"})
            return {KW.PUBLISH_SLOT_INDEX: 0, KW.QUEUE_DEPTH: 4, KW.ENTRY_SLOT_COUNT: 1, KW.SUBSCRIBERS: []}

        client._exchange_control_request = reply
        client._request_publish_slots("app", "topic", 16, "event", 5, 4, retries=0)
        self.assertEqual(client._publish_locks, {"topic": {"sub": joined}})


if __name__ == "__main__":
    unittest.main()
