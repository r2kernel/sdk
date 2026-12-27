from __future__ import annotations

import math
import sys
import threading
import time
import unittest
from pathlib import Path
from unittest.mock import Mock, patch


TUTORIALS = Path(__file__).resolve().parents[1]
for path in (TUTORIALS.parent / "sdk" / "python", TUTORIALS / "lib",
             TUTORIALS / "subsystems" / "component.cleaner_executor"):
    if str(path) not in sys.path:
        sys.path.insert(0, str(path))

from cleaner_executor import CleanerExecutorSubsystem  # noqa: E402
from cleaner_contract import ANGULAR_SCALE, ARM, DISPOSE, DRIVE, GRIPPER, LINEAR_SCALE, NAVIGATE, POSE, SCAN  # noqa: E402
from common import decode_json_text, encode_json_text  # noqa: E402
from providers import CleanerProvider  # noqa: E402
from r2kernel.platform import Outcome, PlatformError  # noqa: E402
from standard_types import BOOL, COMMAND_ACK, EMPTY, STOP_REQUEST, VELOCITY_COMMAND, twist  # noqa: E402


def reply(**result):
    return {"ok": True, "result": result}


class CleanerProviderTest(unittest.TestCase):
    def setUp(self):
        self.node = Mock()
        self.node.name = "component.cleaner_executor"
        self.node.now_ns.return_value = 1_000_000_000
        self.node.start_bound_operation.return_value = {
            "target": "component.original", "operation_id": "op", "ok": True,
        }
        self.provider = CleanerProvider(self.node)

    def test_drive_forwards_a_bounded_absolute_expiry_and_converts_si_to_controller_units(self):
        velocity = twist(linear_x=0.18, linear_y=-0.36, angular_z=math.radians(75))
        self.node.transact_bound_control.return_value = reply(accepted=True)
        for expires, expected in [(2_000_000_000, 1_500_000_000), (1_100_000_000, 1_100_000_000)]:
            with self.subTest(expires=expires):
                self.provider.update_session(DRIVE, "lease", {"twist": velocity}, 3, expires)
                kwargs = self.node.transact_bound_control.call_args.kwargs
                self.assertEqual((kwargs["binding"], kwargs["topic"]), ("mobility", "velocity_command"))
                self.assertEqual((kwargs["request_type"], kwargs["response_type"]), (VELOCITY_COMMAND, COMMAND_ACK))
                self.assertEqual(kwargs["timing"], {
                    "generated_at_sync_ns": 1_000_000_000, "valid_until_sync_ns": expected, "late_policy": "reject",
                })
                self.assertEqual(kwargs["value"]["sequence"], 3)
                sent = kwargs["value"]["twist"]
                self.assertAlmostEqual(sent["linear"]["x"], 0.5)
                self.assertAlmostEqual(sent["linear"]["y"], -1.0)
                self.assertAlmostEqual(sent["angular"]["z"], 0.5)
        self.node.call_bound_procedure.return_value = reply(applied_twist=twist(linear_x=0.5, angular_z=1.0))
        observed = self.provider.observe(DRIVE, "")
        self.assertEqual(observed.payload["applied_twist"], twist(linear_x=LINEAR_SCALE * 0.5, angular_z=ANGULAR_SCALE))

    def test_drive_fails_closed_on_stale_non_planar_or_non_finite_reference(self):
        with self.assertRaisesRegex(PlatformError, "stale_reference"):
            self.provider.update_session(DRIVE, "lease", {"twist": twist()}, 1, 1_000_000_000)
        invalid = twist()
        invalid["angular"]["y"] = 0.5
        for command in (invalid, twist(linear_x=math.nan), twist(angular_z=math.inf)):
            with self.assertRaises(ValueError):
                self.provider.update_session(DRIVE, "lease", {"twist": command}, 2, 2_000_000_000)
        self.node.transact_bound_control.assert_not_called()

    def test_drive_and_expiry_require_positive_acknowledgements(self):
        for response in (reply(accepted=False), reply(accepted=True, deadline_missed=True),
                         {"ok": False, "result": {"accepted": True}}, {"ok": True, "payload": {"accepted": True}}):
            with self.subTest(response=response):
                self.node.transact_bound_control.return_value = response
                self.node.call_bound_procedure.return_value = response
                with self.assertRaises(RuntimeError):
                    self.provider.update_session(DRIVE, "lease", {"twist": twist()}, 2, 2_000_000_000)
                with self.assertRaises(RuntimeError):
                    self.provider.expire_session(DRIVE, "lease")
        self.node.call_bound_procedure.assert_called_with(
            binding="mobility", procedure="stop", params={}, timeout_ms=1000,
            request_type=STOP_REQUEST, response_type=COMMAND_ACK,
        )

    def test_pose_uses_latest_map_event_and_preserves_sample_time(self):
        self.provider.on_pose({"frame_id": "odom"}, 5)
        with self.assertRaisesRegex(PlatformError, "observation_unavailable"):
            self.provider.observe(POSE, "")
        self.provider.on_pose({"frame_id": "map", "quality": 1.0}, 15)
        self.provider.on_pose({"frame_id": "map", "quality": 0.5}, 10)
        latest = self.provider.observe(POSE, "")
        self.assertEqual((latest.observed_ns, latest.payload["quality"]), (15, 1.0))

    def test_scan_uses_tracker_timestamp_and_omits_sector_history(self):
        sample = dict(sampled_at_ns=123, sample_id=5, detections=[{"fresh": True}], source_frame_id="radar")
        self.node.call_bound_procedure.return_value = reply(**encode_json_text(dict(sample, coverage={"sectors": []})))
        observed = self.provider.observe(SCAN, "")
        request, _ = decode_json_text(self.node.call_bound_procedure.call_args.kwargs["params"])
        self.assertEqual(request, {"mode": "radar", "max_range": 0.30, "fov_deg": 30.0, "visualize": True})
        self.assertEqual((observed.observed_ns, observed.revision), (123, 5))
        self.assertEqual(decode_json_text(observed.payload), (sample, True))

    def test_operation_cancellation_waits_for_terminal_state_and_confirmed_stop(self):
        self.provider.start(NAVIGATE, "task", {})
        self.node.query_operation.side_effect = [
            {"ok": True, "operation_id": "op", "state": "running"},
            {"ok": True, "operation_id": "op", "state": "canceled"},
            {"ok": True, "operation_id": "op", "state": "canceled"},
        ]
        self.assertEqual(self.provider.cancel(NAVIGATE, "task", {}).state, "running")
        self.node.cancel_operation.assert_called_once_with(target="component.original", operation_id="op", timeout_ms=300)
        self.node.call_bound_procedure.side_effect = [reply(accepted=False), reply(accepted=True)]
        with self.assertRaisesRegex(RuntimeError, "stop unconfirmed"):
            self.provider.inspect(NAVIGATE, "task", {})
        self.assertEqual(self.provider.reconcile(NAVIGATE, "task", {}).state, "canceled")
        self.node.start_bound_operation.assert_called_once()

    def test_arm_checks_extension_and_requires_confirmed_completion(self):
        for extension in (-0.5, math.nan, 2.0):
            self.assertEqual(self.provider.start(ARM, "invalid", {"value": extension}).state, "failed")
        self.node.start_bound_operation.assert_not_called()
        payload = {"value": 0.8}
        self.assertEqual(self.provider.start(ARM, "task", payload).state, "running")
        args = self.node.start_bound_operation.call_args.kwargs
        self.assertEqual((args["binding"], args["operation"]), ("manipulation", "move_j"))
        self.assertEqual(args["params"]["waypoints"][0]["q"], {"names": ["arm_extension"], "values": [0.8]})
        self.node.query_operation.return_value = {"ok": False, "error_message": "result codec rejected"}
        self.assertEqual(self.provider.inspect(ARM, "task", payload).state, "reconciliation_required")
        self.node.query_operation.return_value = {
            "ok": True, "operation_id": "op", "state": "succeeded", "result": {"completed": True},
        }
        self.assertEqual(self.provider.reconcile(ARM, "task", payload), Outcome("succeeded", {"value": True}))
        self.node.start_bound_operation.assert_called_once()

    def test_gripper_checks_actual_output_polarity(self):
        for closed in (False, True):
            with self.subTest(closed=closed):
                self.node.call_bound_procedure.side_effect = [reply(success=True), reply(value=not closed)]
                expected = Outcome("succeeded", {"value": True})
                self.assertEqual(self.provider.start(GRIPPER, "task", {"value": closed}), expected)
                calls = self.node.call_bound_procedure.call_args_list[-2:]
                self.assertEqual([c.kwargs["procedure"] for c in calls],
                                 ["close" if closed else "open", "get_gripper_state"])
                self.node.call_bound_procedure.side_effect = [reply(success=True), reply(value=closed)]
                result = self.provider.start(GRIPPER, "other", {"value": closed})
                self.assertEqual(result.state, "reconciliation_required")
                self.node.call_bound_procedure.side_effect = [reply(value=not closed)]
                self.assertEqual(self.provider.reconcile(GRIPPER, "other", {"value": closed}), expected)
                self.assertEqual(self.node.call_bound_procedure.call_args.kwargs["procedure"], "get_gripper_state")

    def test_recovery_without_operation_handle_never_dispatches_work(self):
        for name in (ARM, DISPOSE):
            self.assertEqual(self.provider.reconcile(name, "unknown", {}).state, "reconciliation_required")
        self.node.start_bound_operation.assert_not_called()
        self.node.call_bound_procedure.assert_not_called()

    def test_an_uncertain_navigation_ends_only_after_both_confirmations(self):
        for navigator, drive, state in (({"value": False}, {"accepted": True}, "reconciliation_required"),
                                        ({"value": True}, {"accepted": False}, "reconciliation_required"),
                                        ({"value": True}, {"accepted": True}, "failed")):
            with self.subTest(navigator=navigator, drive=drive):
                answers = {"cancel_navigation": navigator, "stop": drive}
                self.node.call_bound_procedure.side_effect = lambda procedure, **_: reply(**answers[procedure])
                outcome = self.provider.reconcile(NAVIGATE, "earlier", {})
                self.assertEqual((outcome.state, outcome.error), (
                    state, "navigation_unconfirmed" if state == "failed" else "navigation_stop_unconfirmed"))
        self.node.start_bound_operation.assert_not_called()

    def test_the_gripper_state_resolves_a_task_from_before_a_restart(self):
        for closed in (False, True):
            for output, state in ((not closed, "succeeded"), (closed, "reconciliation_required")):
                with self.subTest(closed=closed, output=output):
                    self.node.call_bound_procedure.reset_mock()
                    self.node.call_bound_procedure.return_value = reply(value=output)
                    outcome = self.provider.reconcile(GRIPPER, "earlier", {"value": closed})
                    self.assertEqual(outcome.state, state)
                    self.node.call_bound_procedure.assert_called_once()
                    self.assertEqual(self.node.call_bound_procedure.call_args.kwargs["procedure"], "get_gripper_state")
        self.node.call_bound_procedure.side_effect = TimeoutError("no answer")
        with self.assertRaises(TimeoutError):
            self.provider.reconcile(GRIPPER, "earlier", {"value": True})

    def test_the_gripper_is_free_when_its_command_can_have_no_effect_any_more(self):
        now = time.monotonic()
        self.node.call_bound_procedure.return_value = reply(value=True)
        for age, state in ((1.9, "reconciliation_required"), (2.1, "failed")):
            with patch("time.monotonic", return_value=now + age):
                self.provider._gripper_settled = now + 2.0
                outcome = self.provider.reconcile(GRIPPER, "task", {"value": True})
            self.assertEqual((outcome.state, outcome.error), (state, "gripper_readback_mismatch"))

    def test_a_failed_burn_releases_the_incinerator_and_is_not_replayed(self):
        # The incinerator answers false only after its output is confirmed off.
        for fired in (True, False):
            with self.subTest(fired=fired):
                self.node.call_bound_procedure.reset_mock()
                self.node.call_bound_procedure.return_value = reply(value=fired)
                outcome = self.provider.start(DISPOSE, "pulse", {})
                self.assertEqual(outcome.result, {"value": fired})
                self.assertEqual((outcome.state, outcome.error),
                                 ("succeeded", None) if fired else ("failed", "pulse_incomplete"))
                self.node.call_bound_procedure.assert_called_once_with(
                    binding="incinerator", procedure="trigger", params={}, timeout_ms=1500,
                    request_type=EMPTY, response_type=BOOL,
                )

    def test_burn_propagates_failed_envelope_instead_of_domain_false(self):
        for response, message in (
            ({"ok": False, "error_message": "response ownership lost"}, "response ownership lost"),
            ({"ok": False, "error_code": "control_channel_status"}, "control_channel_status"),
            ({"ok": False, "transport": {"error": "Control caller deadline exceeded"}},
             "Control caller deadline exceeded"),
            ({"ok": False, "error_message": "expired", "result": {"value": False}}, "expired"),
            ({"status": 1, "error_message": "handler failed"}, "handler failed"),
        ):
            with self.subTest(response=response):
                self.node.call_bound_procedure.reset_mock()
                self.node.call_bound_procedure.return_value = response
                with self.assertRaisesRegex(RuntimeError, message):
                    self.provider.start(DISPOSE, "pulse", {})
                self.node.call_bound_procedure.assert_called_once()

    def test_burn_rejects_missing_or_non_boolean_acknowledgement(self):
        for result in ({}, {"value": "false"}, {"value": 0}, None):
            with self.subTest(result=result):
                self.node.call_bound_procedure.reset_mock()
                self.node.call_bound_procedure.return_value = {"ok": True, "result": result}
                with self.assertRaisesRegex(RuntimeError, "trigger Procedure returned no boolean value"):
                    self.provider.start(DISPOSE, "pulse", {})
                self.node.call_bound_procedure.assert_called_once()

    def test_burn_preserves_transport_exception_without_replay(self):
        error = TimeoutError("Control request deadline exceeded")
        self.node.call_bound_procedure.side_effect = error
        with self.assertRaises(TimeoutError) as caught:
            self.provider.start(DISPOSE, "pulse", {})
        self.assertIs(caught.exception, error)
        self.assertEqual(self.provider.reconcile(DISPOSE, "pulse", {}).state, "reconciliation_required")
        self.node.call_bound_procedure.assert_called_once()


class CleanerExecutorTest(unittest.TestCase):
    def setUp(self):
        self.node = node = CleanerExecutorSubsystem.__new__(CleanerExecutorSubsystem)
        node._settings = {"executor_period_ms": 1}
        node._stop_worker, node._stopping, node._stopped = (threading.Event() for _ in range(3))
        node._worker = None
        node._logger = Mock()
        node._executor = Mock()
        node.stop_procedure_server = Mock()
        node.stop_event_transport = Mock()

    def test_the_component_keeps_ticking_after_a_failed_tick(self):
        # The worker ended after one error, so nothing repeated an unconfirmed stop.
        ticks = []

        def tick():
            ticks.append(None)
            if len(ticks) == 5:
                self.node._stop_worker.set()
            if len(ticks) < 4:
                raise OSError("disk full")

        self.node._executor.tick.side_effect = tick
        self.node._run()
        self.assertEqual(len(ticks), 5)
        self.node._logger.error.assert_called_once_with("Platform", "Executor tick failed: OSError('disk full')")

    def test_a_ledger_error_during_close_does_not_block_the_next_initialize(self):
        executor = self.node._executor
        executor.close.side_effect = OSError("disk full")
        with self.assertRaisesRegex(OSError, "disk full"):
            self.node.on_terminate()
        self.assertIsNone(self.node._executor)
        self.node.stop_event_transport.assert_called_once_with()
        self.node.on_terminate()
        executor.close.assert_called_once_with()
