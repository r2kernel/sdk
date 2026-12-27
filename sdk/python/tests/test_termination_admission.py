"""No request runs a handler any more once terminate() has begun."""
from __future__ import annotations

import json
import tempfile
import threading
import time
import unittest
from unittest import mock

from r2kernel.datatype.common import DeviceState
from test_control_reregistration import FakeControlCase
from test_lifecycle_problem_reports import _Lifecycle


class TerminationAdmissionTests(FakeControlCase):
    def setUp(self) -> None:
        super().setUp()
        self.calls: list[str] = []
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.subject = _Lifecycle(directory.name)
        self.addCleanup(self.subject.logger.close)
        self.subject._runtime = self.runtime
        self.subject._on_pre_start = lambda: None
        self.subject.on_start = lambda: True
        self.subject.on_terminate = lambda: True
        self.runtime._control_server_enabled = True
        self.runtime._operation_server_enabled = True
        self.runtime._control_endpoint_handlers["typed"] = self.handler("typed")
        self.runtime._raw_control_endpoint_handlers["raw"] = self.handler("raw")
        self.runtime._control_handler = self.handler("catch-all")
        self.runtime._procedure_handlers["work"] = self.handler("work")
        self.runtime._operation_handlers["drive"] = self.handler("drive")
        self.addCleanup(self.runtime._stop_operation_executor)

    def handler(self, name: str):
        return lambda *_args: self.calls.append(name) or {}

    def send(self, topic: str, **message) -> dict:
        return self.runtime._dispatch_control_request(
            {"sender": "app", "topic": topic, "payload": json.dumps(message).encode("utf-8")})

    def send_all(self) -> None:
        for topic in ("typed", "raw", "anything"):
            self.send(topic)
        self.send("procedure.call", procedure="work", request_id="r")

    def background(self, target) -> threading.Thread:
        thread = threading.Thread(target=target, daemon=True)
        thread.start()
        self.addCleanup(thread.join, 5.0)
        return thread

    def test_answers_are_the_same_as_in_the_other_sdks(self) -> None:
        self.send_all()
        self.assertEqual(self.calls, ["typed", "raw", "catch-all", "work"])
        self.runtime.refuse_handlers()
        self.calls.clear()
        for topic in ("typed", "raw", "anything"):
            answer = self.send(topic)
            self.assertEqual((answer["status"], answer["payload"]), (1, b""), topic)
        for topic in ("procedure.call_typed", "procedure.call_typed/work"):
            answer = self.send(topic)
            self.assertEqual((answer["status"], answer["payload"]), (1, b"procedure server is not running"), topic)
        answer = self.send("procedure.call", procedure="work", request_id="r-1")
        self.assertEqual((answer["status"], json.loads(answer["payload"])), (0, {
            "request_id": "r-1", "ok": False, "error_code": "unavailable",
            "error_message": "procedure server is not running"}))
        refused = {"ok": False, "accepted": False, "error_code": "unavailable",
                   "error_message": "operation server is not running"}
        answer = self.send("operation.start", operation="drive", request_id="r-2")
        self.assertEqual((answer["status"], json.loads(answer["payload"])), (0, {"request_id": "r-2", **refused}))
        answer = self.runtime._dispatch_control_request(
            {"sender": "app", "topic": "operation.start_typed/drive", "payload": b""})
        self.assertEqual((answer["status"], json.loads(answer["payload"])), (0, refused))
        self.assertEqual(self.calls, [])
        # These two run no handler of the author.
        for topic in ("operation.query", "operation.cancel"):
            self.assertEqual(json.loads(self.send(topic, operation_id="x")["payload"])["error_code"], "not_found")

    def test_no_handler_runs_during_and_after_the_hook_until_the_next_start(self) -> None:
        def on_terminate() -> bool:
            self.calls.append("hook")
            self.send_all()
            return True

        self.subject.on_terminate = on_terminate
        self.subject.terminate()
        self.send_all()
        self.assertEqual(self.calls, ["hook"])
        self.subject.start()
        self.assertEqual(self.subject._state, DeviceState.OPERATING)
        self.send("typed")
        self.assertEqual(self.calls, ["hook", "typed"])

    def test_requests_are_refused_while_terminate_waits_for_a_transition(self) -> None:
        with self.subject._lifecycle_transition_lock:
            worker = self.background(self.subject.terminate)
            self.assertTrue(self._wait_for(lambda: not self.runtime._handler_admission.is_open, 5.0))
            self.send_all()
            self.subject.start()  # Cannot admit requests again while the termination runs.
            self.send_all()
        worker.join(5.0)
        self.assertEqual(self.calls, [])

    def test_the_hook_follows_a_handler_that_still_ran(self) -> None:
        entered, release = threading.Event(), threading.Event()

        def slow(*_args):
            entered.set()
            release.wait(5.0)
            self.calls.append("command")
            return {}

        self.runtime._control_endpoint_handlers["typed"] = slow
        self.subject.on_terminate = lambda: self.calls.append("hook") or True
        request = self.background(lambda: self.send("typed"))
        self.assertTrue(entered.wait(5.0))
        worker = self.background(self.subject.terminate)
        self.assertTrue(self._wait_for(lambda: not self.runtime._handler_admission.is_open, 5.0))
        release.set()
        worker.join(5.0)
        request.join(5.0)
        self.assertEqual(self.calls, ["command", "hook"])

    def test_a_handler_that_does_not_end_delays_the_hook_only_shortly(self) -> None:
        entered, stopped = threading.Event(), threading.Event()
        self.runtime._procedure_handlers["work"] = lambda *_args: (entered.set(), stopped.wait(5.0)) and {}
        self.subject.on_terminate = lambda: stopped.set() or True  # Some handlers end only with the hook.
        request = self.background(lambda: self.send("procedure.call", procedure="work"))
        self.assertTrue(entered.wait(5.0))
        with mock.patch("r2kernel.core.subsystem_runtime.HANDLER_FINISH_TIMEOUT_S", 0.2):
            started = time.monotonic()
            self.subject.terminate()
        self.assertLess(time.monotonic() - started, 3.0)
        request.join(5.0)
        self.assertTrue(stopped.is_set())
        self.assertIn("A request handler still runs", self.logger.messages("warning")[-1])

    def test_a_handler_can_terminate_its_own_subsystem(self) -> None:
        self.runtime._control_endpoint_handlers["typed"] = lambda *_args: self.subject.terminate() or {}
        self.subject.on_terminate = lambda: self.calls.append("hook") or True
        started = time.monotonic()
        self.send("typed")
        self.assertLess(time.monotonic() - started, 0.9, "terminate() waited for the handler that called it")
        self.assertEqual(self.calls, ["hook"])

    def test_a_hook_can_stop_the_server_itself(self) -> None:
        with mock.patch.object(self.runtime._client, "stop_control_server") as stop:
            self.runtime._control_dispatch_running = True
            self.runtime._operation_server_enabled = False
            self.subject.on_terminate = lambda: self.runtime.stop_control_server() or True
            self.subject.terminate()
        stop.assert_called_once_with()
        self.assertFalse(self.runtime._control_dispatch_running)
        self.assertEqual(self.subject._state, DeviceState.READY)

    def test_a_queued_operation_ends_as_canceled_and_a_running_one_may_finish(self) -> None:
        entered, release = threading.Event(), threading.Event()

        def drive(params, *_args):
            self.calls.append(params["name"])
            entered.set()
            release.wait(5.0)

        self.runtime._operation_handlers["drive"] = drive
        with mock.patch.object(self.runtime, "_publish_operation_state") as published:
            started = [json.loads(self.send("operation.start", operation="drive", params={"name": name})["payload"])
                       for name in ("running", "queued")]
            self.assertTrue(entered.wait(5.0))
            self.subject.terminate()
            release.set()
            self.assertTrue(self.runtime._wait_for_operation_quiescence(timeout_s=5.0))
            states = {call.kwargs["operation_id"]: call.kwargs["state"] for call in published.call_args_list}
        self.assertEqual([states[item["operation_id"]] for item in started], ["succeeded", "canceled"])
        self.assertEqual(self.calls, ["running"])


del FakeControlCase


if __name__ == "__main__":
    unittest.main()
