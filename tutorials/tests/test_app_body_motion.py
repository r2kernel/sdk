from __future__ import annotations

import inspect
import os
from pathlib import Path
import sys
import tempfile
import threading
import unittest
from unittest.mock import Mock, patch


TUTORIALS = Path(__file__).resolve().parents[1]
for path in (TUTORIALS.parent / "sdk" / "python", TUTORIALS / "lib",
             TUTORIALS / "subsystems" / "app.cleaner.teleop"):
    if str(path) not in sys.path:
        sys.path.insert(0, str(path))

from app_base import CleanerApplicationBase  # noqa: E402
from cleaner_contract import ANGULAR_SCALE, ARM, DISPOSE, DRIVE, LINEAR_SCALE, NAVIGATE, app_key, load_settings  # noqa: E402
from r2kernel.platform import PlatformError  # noqa: E402
from standard_types import twist  # noqa: E402
from teleop_app import TeleopCleanerApp  # noqa: E402


class AppBodyMotionTest(unittest.TestCase):
    def setUp(self):
        self.app = TeleopCleanerApp.__new__(TeleopCleanerApp)
        self.app._name = "app.cleaner.teleop"
        self.app._platform_lock = threading.RLock()
        self.app._lease = None
        self.app._open_tasks = set()
        self.app._stopped_at = 0.0
        self.app._settings = load_settings()
        self.app.now_ns = Mock(return_value=10)
        self.client = self.app._client = Mock()
        self.client.open_session.return_value = {"session_id": "drive", "sequence": 0, "expires_ns": 200}
        self.client.update_session.return_value = {"session_id": "drive", "sequence": 1, "expires_ns": 500}
        self.client.read_observations.return_value = {
            "payload": {"applied_twist": twist(linear_x=LINEAR_SCALE * 0.5, angular_z=ANGULAR_SCALE * 0.1)}
        }
        self.client.close_session.return_value = {"state": "closed"}

    def test_velocity_session_is_in_si_and_reports_actual_applied_command(self):
        result = self.app._drive(vx=1.5, vy=-1.5, wz=0.4)
        self.assertTrue(result["accepted"])
        self.assertEqual(result["applied_twist"], twist(linear_x=0.5, angular_z=0.1))
        self.client.update_session.assert_called_once_with(
            "drive", {"twist": twist(linear_x=LINEAR_SCALE, linear_y=-LINEAR_SCALE, angular_z=0.4 * ANGULAR_SCALE),
                      "source": self.app.name}, sequence=1,
        )
        self.client.read_observations.assert_called_once_with(DRIVE)
        self.app._drive(vx=0.1)
        self.client.open_session.assert_called_once()
        self.assertEqual(self.client.update_session.call_args.kwargs, {"sequence": 2})
        self.assertNotIn("dt", inspect.signature(CleanerApplicationBase._drive).parameters)

    def test_external_teleop_dt_is_rejected_with_actionable_error(self):
        with self.assertRaisesRegex(ValueError, "Remove it; command timing is managed by the Component"):
            self.app._command({"action": "drive", "vx": 0.2, "dt": 0.35})

    def test_stop_releases_only_our_lease_and_only_after_confirmation(self):
        self.app._stop_drive()
        self.client.close_session.assert_not_called()
        self.app._drive(vx=0.1)
        self.client.close_session.return_value = {"state": "closing"}
        self.app._settings["drive_lease_ms"] = 0
        with self.assertRaisesRegex(RuntimeError, "stop unconfirmed"):
            self.app._stop_drive()
        self.app._settings["drive_lease_ms"] = 1000
        self.client.get_session.return_value = {"state": "expired"}
        self.assertTrue(self.app._stop_drive()["accepted"])
        self.assertIsNone(self.app._lease)
        self.client.close_session.assert_called_with("drive")
        self.client.get_session.assert_called_once_with("drive")

    def test_generation_change_never_replays_a_drive_reference(self):
        self.client.update_session.side_effect = PlatformError("generation_changed")
        with self.assertRaisesRegex(PlatformError, "generation_changed"):
            self.app._drive(vx=0.2)
        self.assertIsNone(self.app._lease)
        self.client.update_session.assert_called_once()
        self.client.describe_catalog.assert_called_once()

    def test_expired_session_is_replaced_for_a_new_command(self):
        self.app._drive(vx=0.2)
        self.app.now_ns.return_value = 501
        self.app._drive(wz=0.2)
        first, second = self.client.open_session.call_args_list
        self.assertNotEqual(first.kwargs["request_key"], second.kwargs["request_key"])
        self.assertEqual(self.client.update_session.call_args.kwargs["sequence"], 1)

    def test_task_unknown_outcome_stops_collection_without_replay(self):
        self.client.submit_task.return_value = {"task_id": "arm", "state": "queued"}
        self.client.get_task.return_value = {"task_id": "arm", "state": "reconciliation_required",
                                             "error": "operation_unconfirmed"}
        with patch("app_base.time.sleep"), self.assertRaisesRegex(RuntimeError, "operation_unconfirmed"):
            self.app._move_arm(0.5)
        self.assertEqual(self.client.submit_task.call_args.args, (ARM, {"value": 0.5}))
        self.client.get_task.assert_called_once_with(task_id="arm")
        self.client.submit_task.assert_called_once()

    def test_lost_disposal_reply_uses_the_original_key_once(self):
        self.client.submit_task.side_effect = PlatformError("transport_error")
        self.client.get_task.return_value = {"task_id": "pulse", "state": "succeeded", "result": {"value": True}}
        self.assertEqual(self.app._burn(), {"fired": True})
        self.client.submit_task.assert_called_once()
        self.assertEqual(self.client.submit_task.call_args.args, (DISPOSE, {}))
        self.client.get_task.assert_called_once_with(**self.client.submit_task.call_args.kwargs)

    def test_teleop_burn_reports_procedure_failure_without_fired_field(self):
        self.client.submit_task.return_value = {"task_id": "pulse", "state": "failed",
                                                "error": "pulse_incomplete"}
        self.app._set_status = Mock(return_value={})
        self.app._publish_status = Mock()
        result = self.app._command({"action": "burn"})["result"]
        self.assertFalse(result["ok"])
        self.assertIn("pulse_incomplete", result["error"])
        self.assertNotIn("fired", result)
        self.client.submit_task.assert_called_once()

    def test_canceled_navigation_is_an_answer_and_not_an_error(self):
        self.client.submit_task.return_value = {"task_id": "nav", "state": "running"}
        self.client.get_task.return_value = {"task_id": "nav", "state": "canceled"}
        result = self.app._navigate_to_pose(frame_id="map", target_pose={})
        self.assertEqual((result["completed"], result["state"]), (False, "canceled"))
        self.assertEqual(self.client.submit_task.call_args.args[0], NAVIGATE)
        self.assertEqual(self.app._open_tasks, set())

    def test_simulator_keys_are_private_and_stable_per_app(self):
        with tempfile.TemporaryDirectory() as tmp, patch.dict(os.environ, R2KERNEL_CLEANER_KEY_DIR=tmp):
            key = app_key(self.app.name, provision=True)
            self.assertEqual(key, app_key(self.app.name))
            self.assertNotEqual(key, app_key("app.cleaner.radar", provision=True))
            self.assertEqual(key, app_key(self.app.name, provision=True))
            path = Path(tmp) / (self.app.name + ".key")
            path.chmod(0o644)
            with self.assertRaises(PermissionError):
                app_key(self.app.name)
            with self.assertRaises(ValueError):
                app_key("../outside")
