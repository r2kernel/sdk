from __future__ import annotations

import math
import sys
import threading
import time
import unittest
from pathlib import Path
from unittest.mock import Mock, patch


TUTORIALS = Path(__file__).resolve().parents[1]
ROOT = TUTORIALS.parent
LEARNED_APP = TUTORIALS / "subsystems" / "app.cleaner.learned_radar"
for path in (ROOT / "sdk" / "python", TUTORIALS / "lib", LEARNED_APP):
    if str(path) not in sys.path:
        sys.path.insert(0, str(path))

from cleaner_contract import POSE, load_settings  # noqa: E402
from learned_radar_app import LearnedRadarCleanerApp, _RunCancelled  # noqa: E402
from standard_types import pose  # noqa: E402


def make_app() -> LearnedRadarCleanerApp:
    app = LearnedRadarCleanerApp.__new__(LearnedRadarCleanerApp)
    app._name = "app.cleaner.learned_radar"
    app._run_transition_lock = threading.RLock()
    app._run_state_lock = threading.RLock()
    app._command_lock = threading.RLock()
    app._run_generation = 0
    app._stop_loop = threading.Event()
    app._worker = None
    app._loop_period = 0.005
    app._scan_range = 0.30
    app._collect_distance = 0.18
    app._collect_bearing_deg = 7.0
    app._search_period = 32.0
    app._search_started = time.monotonic()
    app._active_target_id = None
    app._target_point = None
    app._radar_session_id = None
    app._survey_until_ns = 0
    app._target_seen_ns = app._ignore_before_ns = app._target_number = 0
    app.now_ns = Mock(return_value=100)
    app._settings = load_settings()
    app._pose_history = [(99, (0.18, 0.50, 0.0))]
    app._progress_tick = 0
    app._model_sha256 = "test-model"
    app._model = Mock()
    app._model.predict.return_value = [0.1, 0.0]
    app._fresh_pose = Mock(return_value=(0.18, 0.50, 0.0))
    app._set_status = Mock(side_effect=lambda **kwargs: kwargs)
    app._status_payload = Mock(side_effect=lambda **kwargs: kwargs)
    app._publish_status = Mock(return_value={})
    app._record_loop_error = Mock()
    app._safe_stop_drive = Mock()
    app._stop_drive = Mock(return_value={"accepted": True})
    return app


class LearnedRadarLifecycleTest(unittest.TestCase):
    def test_stale_detection_cannot_be_selected_for_collection(self) -> None:
        app = make_app()

        self.assertIsNone(
            app._tracked_observation({"source_frame_id":"cleaner_base", "detections":[{"id":"stale-target","fresh":False}]}, app._fresh_pose())
        )
        self.assertIsNone(app._active_target_id)

    def test_new_radar_session_drops_the_previous_map_target(self) -> None:
        app = make_app()
        fresh = {"id": "old", "fresh": True, "observed_at_sync_ns": 99,
                 "distance": 0.15, "bearing_deg": 0.0}
        scan = {"source_frame_id": "cleaner_base", "session_id": "old", "detections": [fresh]}
        self.assertTrue(app._adopt_radar_session(scan["session_id"]))
        self.assertIsNotNone(app._tracked_observation(scan, app._fresh_pose()))
        self.assertIsNotNone(app._tracked_observation({**scan, "detections": []}, app._fresh_pose()))
        self.assertTrue(app._adopt_radar_session("new"))
        self.assertIsNone(app._active_target_id)

    def test_moving_return_uses_the_platform_pose_from_its_acquisition_time(self) -> None:
        app = make_app()
        del app._fresh_pose
        app._pose_history.clear()
        app._platform_lock = threading.RLock()
        app._client = Mock()
        read = app._client.read_observations
        for stamp, x in ((1_000_000_000, 0.2), (1_000_000_000, 0.2), (1_200_000_000, 0.3)):
            read.return_value = {"observed_ns": stamp, "payload": {"frame_id": "map", "pose": pose(x=x, y=0.5, yaw=0)}}
            app.now_ns.return_value = stamp
            current = app._fresh_pose()
        read.assert_called_with(POSE)
        self.assertEqual([stamp for stamp, _ in app._pose_history], [1_000_000_000, 1_200_000_000])
        seen = {"id": "a", "fresh": True, "observed_at_sync_ns": 1_010_000_000, "distance": 0.2, "bearing_deg": 0.0}
        target = app._tracked_observation({"source_frame_id": "cleaner_base", "detections": [seen]}, current)
        self.assertAlmostEqual(app._target_point[0], 0.4)
        self.assertAlmostEqual(target["distance"], 0.1)

    def test_new_session_refreshes_odom_and_surveys_before_driving_away(self) -> None:
        app = make_app()
        app._scan = Mock(return_value={"source_frame_id": "cleaner_base", "session_id": "new", "detections": []})
        app._drive = Mock(return_value={"accepted": True})
        app._loop_once()
        app._drive.assert_called_once_with(vx=0.0, wz=0.0)
        app._stop_drive.assert_called_once_with()
        app._fresh_pose.assert_not_called()
        app._drive.reset_mock()
        app._loop_once()
        self.assertEqual(app._stop_drive.call_count, 2)
        app._drive.assert_not_called()
        app.now_ns.return_value = app._survey_until_ns
        app._loop_once()
        app._drive.assert_called_once()

    def test_delayed_scan_cannot_drive_after_stop_and_worker_is_retained(self) -> None:
        app = make_app()
        entered = threading.Event()
        release = threading.Event()
        drive_calls: list[str] = []

        def blocked_scan(**_kwargs):
            entered.set()
            self.assertTrue(release.wait(5.0))
            return {"source_frame_id":"cleaner_base", "detections": []}

        app._scan = blocked_scan
        app._drive = lambda **_kwargs: drive_calls.append("drive") or {"accepted": True}

        app._start({})
        worker = app._worker
        self.assertIsNotNone(worker)
        self.assertTrue(entered.wait(1.0))

        app._stop({})

        self.assertTrue(worker.is_alive())
        self.assertIs(app._worker, worker)
        app._start({})
        self.assertIs(app._worker, worker)
        app._status_payload.assert_called_with(reason="learned_radar.already_running")

        release.set()
        worker.join(1.0)
        self.assertFalse(worker.is_alive())
        self.assertIsNone(app._worker)
        self.assertEqual(drive_calls, [])

        app._scan = Mock(return_value={"source_frame_id":"cleaner_base", "detections": []})
        app._start({})
        restarted_worker = app._worker
        self.assertIsNotNone(restarted_worker)
        self.assertIsNot(restarted_worker, worker)
        app._stop({})
        restarted_worker.join(1.0)
        self.assertFalse(restarted_worker.is_alive())

    def test_stop_reports_an_end_only_after_its_confirmation(self) -> None:
        for confirmed in (True, False):
            with self.subTest(confirmed=confirmed):
                app = make_app()
                app._safe_stop_drive.return_value = confirmed
                app._stop({})
                self.assertEqual([call.kwargs["active"] for call in app._set_status.call_args_list],
                                 [False] if confirmed else [])

    def test_reset_ends_the_run_first(self) -> None:
        # A degraded App still runs its worker, and Reset is allowed in that state.
        app = make_app()
        app._stop = Mock()
        with patch("app_base.CleanerApplicationBase.on_reset", return_value=True) as reset:
            self.assertTrue(app.on_reset())
        app._stop.assert_called_once_with({})
        reset.assert_called_once_with()

    def test_stop_serializes_with_every_collection_actuation(self) -> None:
        stages = ("open", "extend", "close", "shrink", "burn")
        for blocked_stage in stages:
            with self.subTest(stage=blocked_stage):
                app = make_app()
                stop_event = threading.Event()
                app._stop_loop = stop_event
                app._run_generation = 1
                app._scan = Mock(
                    return_value={
                        "source_frame_id": "cleaner_base",
                        "detections": [
                            {"id": "target", "distance": 0.12, "bearing_deg": 0.0, "fresh": True, "observed_at_sync_ns": 99}
                        ]
                    }
                )
                entered = threading.Event()
                release = threading.Event()
                actions: list[str] = []

                def action(name: str, result: dict[str, bool]):
                    def run(*_args, **_kwargs):
                        actions.append(name)
                        if name == blocked_stage:
                            entered.set()
                            self.assertTrue(release.wait(5.0))
                        return result

                    return run

                app._open_gripper = action("open", {"opened": True})
                app._extend_arm = action("extend", {"completed": True})
                app._close_gripper = action("close", {"closed": True})
                app._shrink_arm = action("shrink", {"completed": True})
                app._burn = action("burn", {"fired": True})
                app._stop_drive = Mock(
                    side_effect=lambda: actions.append("drive_stop") or {"accepted": True}
                )
                app._safe_stop_drive = Mock(
                    side_effect=lambda: actions.append("safe_stop")
                )

                def run_once() -> None:
                    try:
                        app._loop_once(1, stop_event)
                    except _RunCancelled:
                        pass

                worker = threading.Thread(target=run_once)
                app._worker = worker
                worker.start()
                self.assertTrue(entered.wait(1.0), blocked_stage)

                stop_returned = threading.Event()

                def stop() -> None:
                    app._stop({})
                    actions.append("stop_returned")
                    stop_returned.set()

                stopper = threading.Thread(target=stop)
                stopper.start()
                time.sleep(0.02)
                self.assertFalse(stop_returned.is_set(), blocked_stage)

                release.set()
                stopper.join(2.0)
                worker.join(1.0)
                self.assertTrue(stop_returned.is_set(), blocked_stage)
                self.assertFalse(worker.is_alive(), blocked_stage)
                self.assertIsNone(app._worker)

                returned_index = actions.index("stop_returned")
                self.assertEqual(actions[returned_index + 1 :], [], actions)
                blocked_index = actions.index(blocked_stage)
                for later_stage in stages[stages.index(blocked_stage) + 1 :]:
                    self.assertNotIn(later_stage, actions[blocked_index + 1 :], actions)


class LearnedRadarObservationTest(unittest.TestCase):
    @staticmethod
    def mount_transform():
        yaw = math.radians(15.0)
        return {"res": "ok", "translation": [0.08, 0.03, 0.0],
                "rotation_xyzw": [0.0, 0.0, math.sin(yaw / 2.0), math.cos(yaw / 2.0)]}

    @staticmethod
    def sensor_detection(body_x, body_y):
        # Independently invert the declared mount for a known physical body point.
        yaw = math.radians(15.0)
        radar_x = math.cos(yaw) * (body_x - 0.08) + math.sin(yaw) * (body_y - 0.03)
        radar_y = -math.sin(yaw) * (body_x - 0.08) + math.cos(yaw) * (body_y - 0.03)
        return {"id": "mounted-target", "distance": math.hypot(radar_x, radar_y),
                "bearing_deg": math.degrees(math.atan2(radar_y, radar_x)),
                "fresh": True, "observed_at_sync_ns": 99, "sample_id": 4}

    def prepare_loop(self, detection, *, frame="cleaner_radar"):
        app = make_app()
        app._run_generation = 1
        app._scan = Mock(return_value={"source_frame_id": frame, "detections": [detection]})
        app.lookup_frame_transform = Mock(return_value=self.mount_transform())
        app._drive = Mock(return_value={"accepted": True})
        return app

    def test_warm_reset_picks_fresh_near_contact_before_survey_expires(self) -> None:
        app = self.prepare_loop(self.sensor_detection(0.21, 0.0))
        app._radar_session_id = "old"
        app._target_point = (0.7, 0.5)
        app._active_target_id = "old-lock"
        scan = app._scan.return_value
        scan["session_id"] = "reset"
        app._loop_once()
        self.assertIsNone(app._active_target_id)
        app._drive.assert_called_once_with(vx=0.0, wz=0.0)
        app._drive.reset_mock()

        now = app._ignore_before_ns + 1_800_000_000
        app.now_ns.return_value = now
        app._pose_history.append((now - 1, app._fresh_pose()))
        scan["detections"] = [
            {**self.sensor_detection(0.24, 0.06), "id": "far", "observed_at_sync_ns": now - 1},
            {**self.sensor_detection(0.21, 0.0), "id": "near", "observed_at_sync_ns": now - 1},
        ]
        self.assertLess(now, app._survey_until_ns)
        app._loop_once()
        self.assertEqual(app._active_target_id, "near")
        self.assertEqual(app._set_status.call_args.kwargs["action"], "learned_radar.approach")
        app._drive.assert_called_once()

    def test_mounted_observation_reaches_model_in_body_coordinates(self) -> None:
        raw = self.sensor_detection(0.28, 0.06)
        app = self.prepare_loop(raw)

        app._loop_once(1, app._stop_loop)

        app.lookup_frame_transform.assert_called_once_with("cleaner_base", "cleaner_radar")
        features = app._model.predict.call_args.args[0]
        self.assertAlmostEqual(features[1], math.hypot(0.28, 0.06) / 0.30)
        self.assertAlmostEqual(features[2], 0.06 / math.hypot(0.28, 0.06))
        self.assertAlmostEqual(features[3], 0.28 / math.hypot(0.28, 0.06))
        observation = app._set_status.call_args.kwargs["result"]["observation"]
        self.assertEqual(observation["frame_id"], "cleaner_base")
        self.assertAlmostEqual(observation["distance"], math.hypot(0.28, 0.06))
        self.assertAlmostEqual(observation["bearing_deg"], math.degrees(math.atan2(0.06, 0.28)))
        self.assertEqual(raw, self.sensor_detection(0.28, 0.06))

    def test_mounted_reachable_target_uses_body_collection_reach(self) -> None:
        raw = self.sensor_detection(0.15, 0.0)
        self.assertGreater(abs(raw["bearing_deg"]), 7.0)
        app = self.prepare_loop(raw)
        app._wait_for_run = Mock()
        app._open_gripper = Mock(return_value={"opened": True})
        app._extend_arm = Mock(return_value={"completed": True})
        app._close_gripper = Mock(return_value={"closed": True})
        app._shrink_arm = Mock(return_value={"completed": True})
        app._burn = Mock(return_value={"fired": True})

        app._loop_once(1, app._stop_loop)

        app._model.predict.assert_not_called()
        self.assertAlmostEqual(app._extend_arm.call_args.args[0], (0.15 - 0.08) / 0.18)
        app._burn.assert_called_once_with()
        self.assertEqual(app._set_status.call_args.kwargs["action"], "learned_radar.collect_done")
        target = app._set_status.call_args_list[0].kwargs["result"]["target"]
        self.assertEqual((target["fresh"], target["observed_at_sync_ns"], target["sample_id"]), (True, 99, 4))

    def test_stale_detection_does_not_lookup_or_collect(self) -> None:
        app = self.prepare_loop({**self.sensor_detection(0.15, 0.0), "fresh": False})
        app._collect_target = Mock()

        app._loop_once(1, app._stop_loop)

        app.lookup_frame_transform.assert_not_called()
        app._collect_target.assert_not_called()
        self.assertEqual(app._model.predict.call_args.args[0][0], 0.0)

    def test_retained_target_drives_from_pose_between_fresh_returns(self) -> None:
        raw = self.sensor_detection(0.28, 0.06)
        app = self.prepare_loop(raw)
        app._collect_target = Mock()
        app._loop_once(1, app._stop_loop)
        app._model.predict.reset_mock()
        app._drive.reset_mock()
        app.lookup_frame_transform.reset_mock()
        stale = {"id": raw["id"], "fresh": False, "distance": float("nan"), "bearing_deg": float("nan")}
        app._scan.return_value = {"source_frame_id": "cleaner_radar", "detections": [stale]}

        app._loop_once(1, app._stop_loop)

        app._drive.assert_called_once()
        app._model.predict.assert_called_once()
        app._collect_target.assert_not_called()
        self.assertEqual(app._set_status.call_args.kwargs["result"]["observation"]["source"], "tracked_pose")
        app._drive.reset_mock()
        app._model.predict.reset_mock()
        app._scan.return_value = {"source_frame_id": "cleaner_radar", "detections": [raw]}
        app._loop_once(1, app._stop_loop)
        app._model.predict.assert_called_once()
        app._drive.assert_called_once()
        self.assertEqual(app._set_status.call_args.kwargs["action"], "learned_radar.approach")

    def test_retired_target_resumes_exploration(self) -> None:
        app = self.prepare_loop(self.sensor_detection(0.28, 0.06))
        app._loop_once(1, app._stop_loop)
        app.now_ns.return_value += 5_000_000_000
        app._model.predict.reset_mock()
        app._scan.return_value = {"source_frame_id": "cleaner_radar", "detections": []}

        app._loop_once(1, app._stop_loop)

        self.assertIsNone(app._active_target_id)
        self.assertEqual(app._model.predict.call_args.args[0][0], 0.0)
        self.assertEqual(app._set_status.call_args.kwargs["action"], "learned_radar.explore")

    def test_retained_active_target_has_priority_over_new_fresh_target(self) -> None:
        raw = self.sensor_detection(0.27, 0.05)
        app = self.prepare_loop(raw)
        app._loop_once(1, app._stop_loop)
        anchor = app._target_point
        app._scan.return_value["detections"] = [{**raw, "id":"other", "bearing_deg":-90.0}]
        app._loop_once(1, app._stop_loop)
        self.assertEqual(app._target_point, anchor)
        self.assertEqual(app._set_status.call_args.kwargs["result"]["observation"]["source"], "tracked_pose")

    def test_canceled_run_cannot_issue_waiting_stop(self) -> None:
        app = make_app()
        app._run_generation = 1
        app._active_target_id = "active"
        app._stop_loop.set()
        with self.assertRaises(_RunCancelled):
            app._wait_for_target_sample(1, app._stop_loop)
        app._stop_drive.assert_not_called()
        app._set_status.assert_not_called()

    def test_failed_transform_cannot_drive_or_collect(self) -> None:
        app = self.prepare_loop(self.sensor_detection(0.15, 0.0))
        app.lookup_frame_transform.return_value = {"res": "error", "error": "no current transform path"}
        app._collect_target = Mock()

        with self.assertRaisesRegex(RuntimeError, "no current transform path"):
            app._loop_once(1, app._stop_loop)

        app._model.predict.assert_not_called()
        app._drive.assert_not_called()
        app._collect_target.assert_not_called()

    def test_unknown_frame_cannot_drive(self) -> None:
        app = self.prepare_loop(self.sensor_detection(0.28, 0.06), frame="unknown_sensor")
        with self.assertRaisesRegex(ValueError, "unsupported radar observation frame"):
            app._loop_once(1, app._stop_loop)
        app._drive.assert_not_called()


if __name__ == "__main__":
    unittest.main()
