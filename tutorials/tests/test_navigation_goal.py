"""The goal loop of the Navigation Component: canceling, and a drive that takes no command."""
from __future__ import annotations

import sys
import threading
import time
import unittest
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import Mock


TUTORIALS = Path(__file__).resolve().parents[1]
for path in (TUTORIALS.parent / "sdk" / "python", TUTORIALS / "lib", TUTORIALS / "support" / "python",
             TUTORIALS / "subsystems" / "component.navigation"):
    if str(path) not in sys.path:
        sys.path.insert(0, str(path))

from navigation import NavigationSubsystem  # noqa: E402


def navigator() -> NavigationSubsystem:
    node = NavigationSubsystem.__new__(NavigationSubsystem)
    node._name = "component.navigation"
    node._position_tolerance, node._yaw_tolerance = 0.018, 0.07
    node._max_linear, node._max_angular = 0.7, 0.3
    node._drive_timeout_s = 0.3
    node._goal_lock = threading.Lock()
    node._canceled_at_ns = 0
    node._last_control_tick_ns = None
    node._active_operation_id = ""
    node._logger = Mock()
    node.now_ns = time.time_ns
    node.publish_event = Mock()
    node._fresh_pose = Mock(return_value=(0.0, 0.0, 0.0))
    node.call_bound_procedure = Mock(return_value={"ok": True, "result": {"accepted": True}})
    node.transact_bound_control = Mock(return_value={"ok": True, "result": {"accepted": True}})
    return node


def goal_context() -> SimpleNamespace:
    return SimpleNamespace(operation_id="goal", accepted_at_sync_ns=time.time_ns(), is_cancel_requested=lambda: False,
                           canceled=Mock(), publish_feedback=Mock())


class NavigationGoalTest(unittest.TestCase):
    def test_cancel_answers_only_after_the_goal_has_ended(self) -> None:
        node = navigator()
        moving = threading.Event()
        node.transact_bound_control.side_effect = lambda **_: moving.set() or {"ok": True, "result": {"accepted": True}}
        result = {}
        goal = threading.Thread(target=lambda: result.update(node._run_goal((1.0, 0.0, 0.0), context=goal_context())))
        goal.start()
        self.assertTrue(moving.wait(3.0))
        self.assertEqual(node._cancel_navigation({}), {"value": True})
        commands = node.transact_bound_control.call_count
        self.assertFalse(node._goal_lock.locked())
        goal.join(3.0)
        self.assertFalse(result["completed"])
        self.assertEqual(node.transact_bound_control.call_count, commands)

    def test_a_goal_that_does_not_end_is_not_reported_as_canceled(self) -> None:
        node = navigator()
        with node._goal_lock:
            self.assertEqual(node._cancel_navigation({}), {"value": False})

    def test_cancel_also_ends_a_goal_that_was_accepted_but_not_started(self) -> None:
        node = navigator()
        waiting = goal_context()
        node._cancel_navigation({})
        self.assertFalse(node._run_goal((1.0, 0.0, 0.0), context=waiting)["completed"])
        waiting.canceled.assert_called_once()
        node.transact_bound_control.assert_not_called()

    def test_a_goal_fails_when_the_drive_accepts_nothing_for_the_timeout(self) -> None:
        for refusal in ({"accepted": False, "reason": "drive is paused"}, {"accepted": True, "deadline_missed": True}):
            with self.subTest(refusal=refusal):
                node = navigator()
                node.transact_bound_control.return_value = {"ok": True, "result": refusal}
                started = time.monotonic()
                with self.assertRaisesRegex(RuntimeError, "accepted no command"):
                    node._run_goal((1.0, 0.0, 0.0), context=goal_context())
                self.assertGreaterEqual(time.monotonic() - started, 0.3)
                node.call_bound_procedure.assert_called()

    def test_a_single_refused_command_does_not_end_the_goal(self) -> None:
        node = navigator()
        replies = iter([{"accepted": False}, {"accepted": True}] * 4)

        def drive(**_):
            reply = next(replies, None)
            if reply is None:
                node._fresh_pose.return_value = (1.0, 0.0, 0.0)
                reply = {"accepted": True}
            return {"ok": True, "result": reply}

        node.transact_bound_control.side_effect = drive
        self.assertTrue(node._run_goal((1.0, 0.0, 0.0), context=goal_context())["completed"])


if __name__ == "__main__":
    unittest.main()
