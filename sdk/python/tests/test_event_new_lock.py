"""After a restart of Control, a subscriber gets a new lock for the same slots. Every Event must arrive once."""
from __future__ import annotations

import mmap
import signal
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
    client._publish_order = {}
    client._publish_running = {}
    return client


class PublishFromSignalHandlerTest(unittest.TestCase):
    def test_a_handler_can_publish_the_topic_that_it_interrupted(self) -> None:
        # SIGTERM can arrive while the main thread publishes; `terminate()` then
        # publishes the safe state from `on_terminate`, on the same thread.
        for depth, expected in ((1, {0: (1, b"safe")}), (2, {0: (0, b"running"), 1: (1, b"safe")})):
            for before in (True, False):
                with self.subTest(depth=depth, before_the_write=before):
                    self.assertEqual(self._interrupted(depth, before), expected)

    def _interrupted(self, depth: int, before: bool) -> dict[int, tuple[int, bytes]]:
        """What is in the slots after a handler published during `running`."""
        client = self._publisher(depth)
        slots: dict[int, tuple[int, bytes]] = {}

        def write(_topic, slot, payload, generation, _timestamp):
            handler = lambda: self.assertTrue(client.publish_event(topic="state", payload=b"safe", timestamp=2))
            if payload == b"running" and before:
                handler()
            slots[slot] = (generation, payload)
            if payload == b"running" and not before:
                handler()
            return True

        client._write_publish_payload = write
        publisher = threading.Thread(target=client.publish_event, daemon=True,
                                     kwargs={"topic": "state", "payload": b"running", "timestamp": 1})
        publisher.start()
        publisher.join(2)
        self.assertFalse(publisher.is_alive(), "the publisher waits for itself")
        self.assertEqual((client._publish_topic_generations["state"], client._publish_running), (2, {}))
        return slots

    def _publisher(self, depth: int) -> EventClient:
        client = _bare_client(_Locks())
        client._core_mode = "python"
        client._publish_slots = {"state": 0}
        client._topic_max_sizes = client._publish_entry_slot_counts = {}
        client._publish_queue_depths = {"state": depth}
        client._wait_for_publish_subscribers = client._release_publish_locks = lambda _topic: None
        return client

    def test_a_handler_during_the_second_write_of_an_event_keeps_the_newest_one(self) -> None:
        client = self._publisher(1)
        writes: list[tuple[int, bytes]] = []
        handlers = [b"safe1", b"safe2"]  # One during `running`, one during the second write of `safe1`.

        def write(_topic, _slot, payload, generation, _timestamp):
            if payload == b"running" or (generation, payload) in writes:
                if handlers:
                    client.publish_event(topic="state", payload=handlers.pop(0), timestamp=2)
            writes.append((generation, payload))
            return True

        client._write_publish_payload = write
        client.publish_event(topic="state", payload=b"running", timestamp=1)
        self.assertEqual((handlers, writes[-1]), ([], (2, b"safe2")))

    def test_a_handler_while_the_number_is_taken_keeps_its_event(self) -> None:
        # Possible in Python 3.9. The handler reads the same number as the Event that it interrupts.
        for depth in (1, 4):
            with self.subTest(depth=depth):
                client = self._publisher(depth)
                handlers = [b"safe1", b"safe2"]
                slots: dict[int, tuple[int, bytes]] = {}

                class Numbers(dict):
                    def __getitem__(self, topic):
                        number = super().__getitem__(topic)
                        if handlers:
                            client.publish_event(topic="state", payload=handlers.pop(0), timestamp=2)
                        return number

                client._publish_topic_generations = Numbers()
                client._write_publish_payload = lambda _topic, slot, payload, generation, _timestamp: (
                    slots.__setitem__(slot, (generation, payload)) or True)
                client.publish_event(topic="state", payload=b"running", timestamp=1)
                written = sorted(slots.values())
                self.assertEqual(len({number for number, _ in written}), min(depth, 3))
                self.assertEqual(client._publish_topic_generations["state"], max(written)[0] + 1)
                if depth > 1:
                    self.assertEqual({payload for _, payload in written}, {b"safe1", b"safe2", b"running"})

    def test_every_event_of_a_handler_that_the_depth_can_hold_stays(self) -> None:
        client = self._publisher(4)
        slots: dict[int, tuple[int, bytes]] = {}

        def write(_topic, slot, payload, generation, _timestamp):
            if payload == b"running":
                for number in range(6):
                    client.publish_event(topic="state", payload=b"safe%d" % number, timestamp=2)
            slots[slot] = (generation, payload)
            return True

        client._write_publish_payload = write
        client.publish_event(topic="state", payload=b"running", timestamp=1)
        self.assertEqual(sorted(slots.values()), [(3, b"safe2"), (4, b"safe3"), (5, b"safe4"), (6, b"safe5")])

    def test_the_newest_event_stays_whenever_a_real_signal_comes(self) -> None:
        for depth in (1, 2):
            with self.subTest(depth=depth):
                client = self._publisher(depth)
                slots: dict[int, tuple[int, bytes]] = {}
                handled = 0

                def write(_topic, slot, payload, generation, _timestamp):
                    slots[slot] = (generation, payload)
                    return True

                def handler(_signal, _frame):
                    nonlocal handled
                    handled += 1
                    client.publish_event(topic="state", payload=b"safe%d" % handled, timestamp=2)

                client._write_publish_payload = write
                previous = signal.signal(signal.SIGALRM, handler)
                self.addCleanup(signal.signal, signal.SIGALRM, previous)
                generations = client._publish_topic_generations
                signal.setitimer(signal.ITIMER_REAL, 0.0005, 0.0005)
                try:
                    published, end = 0, time.monotonic() + 0.7
                    while time.monotonic() < end:
                        client.publish_event(topic="state", payload=b"running", timestamp=1)
                        published += 1
                        count = generations["state"]
                        newest = max(slots.values())[0]
                        if generations["state"] == count:  # No signal came in between.
                            self.assertEqual(newest + 1, count)
                finally:
                    signal.setitimer(signal.ITIMER_REAL, 0)
                self.assertGreater(handled, 50)
                self.assertEqual(client._publish_topic_generations["state"], published + handled)
                self.assertEqual(client._publish_running, {})

    def test_a_handler_that_raises_leaves_a_publisher_that_works(self) -> None:
        client = self._publisher(1)
        written: list[tuple[int, bytes]] = []

        def write(_topic, _slot, payload, generation, _timestamp):
            if payload == b"interrupted":
                raise KeyboardInterrupt
            written.append((generation, payload))
            return True

        client._write_publish_payload = write
        with self.assertRaises(KeyboardInterrupt):
            client.publish_event(topic="state", payload=b"interrupted", timestamp=1)
        self.assertEqual(client._publish_running, {})
        # Another thread can publish, too: the order of the topic is free again.
        thread = threading.Thread(target=client.publish_event, daemon=True,
                                  kwargs={"topic": "state", "payload": b"next", "timestamp": 2})
        thread.start()
        thread.join(2)
        self.assertEqual(written, [(1, b"next")])

    def test_a_failed_write_keeps_its_number(self) -> None:
        client = self._publisher(1)
        results = [False, True]
        written = []
        client._write_publish_payload = lambda _topic, _slot, _payload, generation, _time: (
            written.append(generation) or results.pop(0))
        for expected in (False, True):
            self.assertIs(client.publish_event(topic="state", payload=b"x", timestamp=1), expected)
        self.assertEqual(written, [0, 0])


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

    def _name(self, slot: int, publisher: bytes, at: int, published: bytes | None = None) -> None:
        """Adds the name of the publisher on another host, as `publish` in shm.rs of the Core does."""
        buffer, start = self.pool._shm.buf, slot * self.pool.slot_size
        buffer[start + 1] = len(publisher)
        value = (published or bytes(buffer[start + 48:start + 56])) + publisher
        buffer[at:at + len(value)] = value

    def test_an_event_of_another_host_names_its_publisher(self) -> None:
        capacity = self.pool.slot_size - 64
        for size in (0, 10, capacity - 12, capacity - 11, capacity):
            behind = 64 + size if size + 12 <= capacity else self.pool.slot_size + 64
            with self.subTest(size=size):
                self.pool.publish(0, b"p" * size, 1, 1, 2)
                self.assertIsNone(self.pool.snapshot(0).source)
                self._name(0, b"base", behind)
                snapshot = self.pool.snapshot(0)
                self.assertEqual((snapshot.payload, snapshot.source), (b"p" * size, "base"))
                self._name(0, b"base", behind, bytes(8))  # The name of an earlier Event.
                self.assertIsNone(self.pool.snapshot(0).source)
                self._name(0, b"\xff\xff\xff\xff", behind)
                self.assertIsNone(self.pool.snapshot(0).source)
        self.pool.publish(7, b"p" * capacity, 1, 1, 2)
        self._name(7, b"base", 7 * 128 + 64)  # No slot follows the last one.
        self.assertIsNone(self.pool.snapshot(7).source)

    def test_the_metadata_names_the_publisher(self) -> None:
        names: list[str] = []
        self.client._topic_handlers["topic"] = lambda payload, _ts, timing: (
            self.received.append(payload), names.append(timing.publisher))
        self.offer(True)
        self.send(0, b"0")
        self.expect([b"0"])
        self.write(1, b"1")
        self._name(1, b"base", 128 + 64 + 1)
        self.lock.release()
        self.expect([b"0", b"1"])
        self.assertEqual(names, ["app", "base"])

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

    def test_events_that_two_threads_publish_at_the_same_time_all_arrive(self) -> None:
        # Two goals of one Operation can end at the same moment.
        count, written = 40, []
        client = _bare_client(_Locks())
        client._core_mode = "python"
        client._startup_barrier_ms = 0
        client._publish_queue_depths = client._publish_entry_slot_counts = {}
        client._topic_max_sizes = {}
        client._publish_slots["topic"] = 0

        def write(_topic, _slot, payload, generation, _timestamp) -> bool:
            time.sleep(0.0005)  # The other thread runs while this one writes.
            written.append((generation, payload))
            return True

        client._write_publish_payload = write
        send = lambda name: [client.publish_event(topic="topic", payload=name, timestamp=1) for _ in range(count)]
        threads = [threading.Thread(target=send, args=(name,)) for name in (b"first", b"second")]
        for thread in threads:
            thread.start()
        for thread in threads:
            thread.join()
        self.assertEqual([generation for generation, _ in written], list(range(2 * count)))


if __name__ == "__main__":
    unittest.main()
