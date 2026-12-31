"""``register_operation(..., concurrent=True)`` runs every goal on a thread of its own.

Without it, a goal waits until the handler of the one before has returned, so a provider
cannot end the running goal when a new one arrives.
"""
from __future__ import annotations

import sys
import threading
import unittest
from unittest import mock

from test_operation_event_sequence_fixture import CONTRACT, OPERATION, _runtime, _wait


class ConcurrentOperationTest(unittest.TestCase):
    def setUp(self) -> None:
        self.runtime = _runtime()
        self.runtime._ensure_endpoint_plane_available = lambda *_args, **_kwargs: None
        self.runtime._stop_control_dispatch_server = lambda: None
        self.newest, self.started = threading.Event(), []

    def register(self, **options) -> None:
        def handler(params, context):
            mine = self.newest = threading.Event()
            self.started.append(params["goal"])
            while not context.is_cancel_requested() and self.newest is mine and not params.get("last"):
                mine.wait(0.005)
            return {"success": self.newest is mine, "status": params["goal"]}

        self.runtime.register_operation(OPERATION, handler, **CONTRACT, **options)

    def start(self, **params) -> str:
        return self.runtime._accept_operation(operation=OPERATION, params=params, created_ts=self.runtime.now_ns(),
                                              request_context=None, result_type=CONTRACT["result_type"])["operation_id"]

    def record(self, operation_id):
        return self.runtime._operation_records[operation_id]

    def test_a_new_goal_reaches_its_handler_while_the_old_one_runs(self) -> None:
        self.register(concurrent=True)
        first = self.start(goal="first")
        _wait(lambda: self.started == ["first"])
        second = self.start(goal="second", last=True)
        _wait(lambda: self.record(first).state == self.record(second).state == "succeeded")
        self.assertEqual((self.record(first).result["success"], self.record(second).result["success"]), (False, True))
        _wait(lambda: not self.runtime._concurrent_operation_threads)

    def test_without_it_the_new_goal_waits(self) -> None:
        self.register(concurrent=True)
        self.register()  # a new registration decides again
        first = self.start(goal="first")
        _wait(lambda: self.started == ["first"])
        second = self.start(goal="second", last=True)
        self.newest.wait(0.1)
        self.assertEqual((self.started, self.record(second).state), (["first"], "queued"))
        self.record(first).cancel_requested = True
        _wait(lambda: self.record(second).state == "succeeded")
        self.runtime._stop_operation_executor()

    def test_a_handler_that_calls_exit_ends_its_goal_as_failed(self) -> None:
        for concurrent in (True, False):
            with self.subTest(concurrent=concurrent):
                self.runtime.register_operation(OPERATION, lambda *_: sys.exit(3), **CONTRACT, concurrent=concurrent)
                goal = self.start(goal="exit")
                _wait(lambda: self.record(goal).state == "failed")
                self.assertIn("sys.exit(3)", self.record(goal).error_message)
        self.runtime._stop_operation_executor()

    def test_a_stop_cancels_and_ends_every_running_goal(self) -> None:
        self.register(concurrent=True)
        started = [self.start(goal="only")]
        _wait(lambda: self.started == ["only"])
        self.runtime._stop_operation_server()
        self.assertEqual([self.record(item).state for item in started], ["canceled"])
        self.assertEqual(self.runtime._concurrent_operation_threads, set())

    def test_a_goal_without_a_thread_is_refused_and_leaves_nothing(self) -> None:
        for concurrent in (True, False):
            with self.subTest(concurrent=concurrent):
                self.register(concurrent=concurrent)
                with mock.patch.object(threading.Thread, "start", side_effect=RuntimeError("can't start new thread")):
                    with self.assertRaisesRegex(RuntimeError, "new thread"):
                        self.start(goal="none")
                self.assertEqual(self.runtime._operation_records, {})
                self.runtime._stop_operation_server()


if __name__ == "__main__":
    unittest.main()
