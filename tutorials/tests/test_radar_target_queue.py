from __future__ import annotations

import math
import sys
import threading
import unittest
from pathlib import Path
from unittest.mock import Mock, patch


ROOT = next(parent for parent in Path(__file__).resolve().parents if (parent / "subsystems").is_dir())
RADAR_DIR = ROOT / "subsystems" / "app.cleaner.radar"
if str(RADAR_DIR) not in sys.path:
    sys.path.insert(0, str(RADAR_DIR))

from radar_app import RadarCleanerApp, RadarTargetQueue  # noqa: E402
from cleaner_contract import POSE, load_settings  # noqa: E402
from standard_types import pose  # noqa: E402
from navigation_math import body_pose_in_radar, resolve_target_pose  # noqa: E402


def target_queue() -> RadarTargetQueue:
    settings = load_settings()
    return RadarTargetQueue(
        loss_timeout_s=settings["radar_lock_timeout_s"], match_radius_m=settings["radar_match_radius_m"],
    )


def radar_mount_transform() -> dict[str, object]:
    half_yaw = math.radians(7.5)
    return {
        "res": "ok",
        "translation": [0.08, 0.03, 0.0],
        "rotation_xyzw": [0.0, 0.0, math.sin(half_yaw), math.cos(half_yaw)],
    }


class RadarTargetQueueTest(unittest.TestCase):
    def test_new_contacts_do_not_replace_active_target(self) -> None:
        queue = target_queue()
        first = {"id": "a", "map_x": 0.3, "map_y": 0.5}
        other = {"id": "b", "map_x": 0.4, "map_y": 0.5}
        same_after_turn = {**first, "id": "new", "map_x": 0.301}
        self.assertEqual(queue.select([first]), first)
        anchor = queue.anchor.copy()
        self.assertEqual(queue.select([other, same_after_turn]), same_after_turn)
        self.assertEqual(queue.anchor, anchor)
        queue.complete_active()
        self.assertEqual(queue.select([other]), other)
        self.assertNotEqual(queue.anchor["number"], anchor["number"])

    def test_empty_sweep_and_reused_id_do_not_replace_lock(self) -> None:
        queue = target_queue()
        first = {"id": "a", "map_x": 0.3, "map_y": 0.5}
        queue.select([first])
        anchor = queue.anchor.copy()
        self.assertIsNone(queue.select([]))
        self.assertIsNone(queue.select([{**first, "map_y": 0.55}]))
        self.assertEqual(queue.anchor, anchor)
        self.assertEqual(queue.select([first]), first)

    def test_timeout_retires_an_unconfirmed_lock_even_when_its_last_sample_repeats(self) -> None:
        queue = target_queue()
        first = {"id": "a", "map_x": 0.30, "map_y": 0.50}
        other = {"id": "b", "map_x": 0.40, "map_y": 0.50}
        with patch("radar_app.time.monotonic", side_effect=[100.0, 100.5, 104.1, 104.3]):
            self.assertEqual(queue.select([first]), first)
            queue.select([{**first, "observation_age_ms": 500}])
            self.assertIsNone(queue.select([other]))
            self.assertEqual(queue.anchor["number"], 1)
            self.assertEqual(queue.select([other]), other)
            self.assertEqual(queue.anchor["number"], 2)

    def test_long_reposition_allows_a_complete_stationary_sweep(self) -> None:
        queue = target_queue()
        first = {"id": "a", "map_x": 0.30, "map_y": 0.50}
        other = {"id": "b", "map_x": 0.40, "map_y": 0.50}
        with patch("radar_app.time.monotonic", side_effect=[100.0, 106.1, 108.9]):
            queue.select([first])
            queue.last_motion_end = 106.0
            self.assertIsNone(queue.select([other]))
            self.assertEqual(queue.select([other, first]), first)

    def test_new_radar_session_retires_the_previous_lock(self) -> None:
        queue = target_queue()
        first = {"id": "a", "map_x": 0.30, "map_y": 0.50}
        other = {"id": "b", "map_x": 0.40, "map_y": 0.50}
        queue.select([first], session_id="before-reset")
        self.assertIsNone(queue.select([other], session_id="before-reset"))
        self.assertEqual(queue.select([other], session_id="after-reset"), other)
        self.assertEqual(queue.anchor["number"], 2)


class RadarNavigationTest(unittest.TestCase):
    def setUp(self) -> None:
        self.app = RadarCleanerApp.__new__(RadarCleanerApp)
        self.app._settings = load_settings()
        self.app._platform_lock = threading.Lock()
        self.app._status_lock = threading.RLock()
        self.app._stop_loop = threading.Event()
        self.app._progress_tick = 0
        self.app._client = Mock()
        self.app._client.read_observations.return_value = {
            "observed_ns": 1, "payload": {"frame_id": "map", "pose": pose(x=0, y=0, yaw=0)},
        }

    def test_map_tracking_rejects_unmatched_pose_and_uses_platform_observation(self) -> None:
        read = self.app._client.read_observations
        read.return_value["payload"]["pose"] = pose(x=0.3, y=0.4, yaw=math.pi / 2)
        track = {"distance": 0.1, "bearing_deg": 0, "observed_at_sync_ns": 1}
        contacts = self.app._map_contacts([track, {**track, "observed_at_sync_ns": 500_000_000}], None)
        read.assert_called_once_with(POSE)
        self.assertEqual(len(contacts), 1)
        self.assertAlmostEqual(contacts[0]["map_x"], 0.3)
        self.assertAlmostEqual(contacts[0]["map_y"], 0.5)

    def test_turn_in_reach_then_wait_for_a_settled_observation(self) -> None:
        app = self.app
        app._scan_range = 0.30
        app._collect_distance = 0.18
        app._collect_bearing_deg = 5.0
        app._minimum_collect_distance = 0.07
        app._targets = target_queue()
        detection = {
            "id": "before-turn", "distance": 0.10, "bearing_deg": 90.0,
            "fresh": True, "observed_at_sync_ns": 1, "observation_age_ms": 50,
        }
        app._scan = Mock(return_value={"source_frame_id": "cleaner_base", "detections": [detection]})
        app._set_status = Mock()
        app._publish_status = Mock()
        app._navigate_to_pose = Mock(return_value={"completed": True})
        app._collect_target = Mock()
        with patch("radar_app.time.monotonic", return_value=10.0) as clock:
            app._loop_once()
            goal = app._navigate_to_pose.call_args.kwargs["target_pose"]
            self.assertEqual(goal["position"]["x"], 0.0)
            self.assertEqual(goal["position"]["y"], 0.0)
            clock.return_value = 10.21
            app._loop_once()
            self.assertEqual(app._set_status.call_args.kwargs["action"], "radar.awaiting_rescan")
            app._collect_target.assert_not_called()
            clock.return_value = 10.5
            detection.update(id="after-turn", bearing_deg=0.0, observed_at_sync_ns=500_000_001)
            app._client.read_observations.return_value = {
                "observed_ns": 500_000_001, "payload": {"frame_id": "map", "pose": pose(x=0, y=0, yaw=math.pi / 2)},
            }
            app._loop_once()
        app._navigate_to_pose.assert_called_once()
        app._collect_target.assert_called_once()
        self.assertEqual(app._collect_target.call_args.args[0]["id"], "after-turn")

    def test_collect_extension_uses_body_distance_not_sensor_range(self) -> None:
        app = self.app
        app._targets = target_queue()
        app._set_status = Mock()
        app._publish_status = Mock()
        app._open_gripper = Mock(return_value={"opened": True})
        app._extend_arm = Mock(return_value={"reached": True})
        app._close_gripper = Mock(return_value={"closed": True})
        app._shrink_arm = Mock(return_value={"retracted": True})
        app._burn = Mock(return_value={"fired": True})

        with patch("radar_app.time.sleep"):
            app._collect_target({"id": "mounted", "distance": 0.076}, body_distance=0.15)

        app._extend_arm.assert_called_once()
        self.assertAlmostEqual(app._extend_arm.call_args.args[0], (0.15 - 0.08) / 0.18)
        self.assertEqual(app._set_status.call_args.kwargs["action"], "radar.collect_done")

    def test_mounted_radar_target_is_collected_using_body_gripper_geometry(self) -> None:
        app = self.app
        app._scan_range = 0.30
        app._collect_distance = 0.18
        app._collect_bearing_deg = 5.0
        app._minimum_collect_distance = 0.07
        app._targets = target_queue()
        transform = radar_mount_transform()
        radar_x, radar_y, _ = body_pose_in_radar(0.15, 0.0, 0.0, transform)
        app._scan = Mock(return_value={
            "source_frame_id": "cleaner_radar",
            "detections": [{
                "id": "trash-mounted",
                "distance": math.hypot(radar_x, radar_y),
                "bearing_deg": math.degrees(math.atan2(radar_y, radar_x)),
                "fresh": True, "observed_at_sync_ns": 1, "observation_age_ms": 0,
            }],
        })
        app.lookup_frame_transform = Mock(return_value=transform)
        app._collect_target = Mock()
        app._navigate_to_pose = Mock()

        app._loop_once()

        app.lookup_frame_transform.assert_called_once_with("cleaner_base", "cleaner_radar")
        app._collect_target.assert_called_once()
        self.assertAlmostEqual(app._collect_target.call_args.kwargs["body_distance"], 0.15)
        app._navigate_to_pose.assert_not_called()

    def test_mounted_radar_goal_round_trips_through_navigation_spatial_lookup(self) -> None:
        app = self.app
        app._scan_range = 0.30
        app._collect_distance = 0.18
        app._collect_bearing_deg = 5.0
        app._minimum_collect_distance = 0.07
        app._targets = target_queue()
        transform = radar_mount_transform()
        radar_x, radar_y, _ = body_pose_in_radar(0.28, 0.0, 0.0, transform)
        app._scan = Mock(return_value={
            "source_frame_id": "cleaner_radar",
            "detections": [{
                "id": "trash-mounted-far",
                "distance": math.hypot(radar_x, radar_y),
                "bearing_deg": math.degrees(math.atan2(radar_y, radar_x)),
                "fresh": True, "observed_at_sync_ns": 1, "observation_age_ms": 0,
            }],
        })
        app.lookup_frame_transform = Mock(return_value=transform)
        app._set_status = Mock()
        app._publish_status = Mock()
        app._navigate_to_pose = Mock(return_value={"completed": True, "state": "succeeded"})

        app._loop_once()

        app._navigate_to_pose.assert_called_once()
        call = app._navigate_to_pose.call_args.kwargs
        self.assertEqual(call["frame_id"], "cleaner_radar")
        body_goal = resolve_target_pose(
            frame_id=call["frame_id"],
            target_pose=call["target_pose"],
            current_map_pose=(0.0, 0.0, 0.0),
            body_radar_transform=transform,
        )
        self.assertAlmostEqual(body_goal[0], 0.28 - 0.18 * 0.82, places=9)
        self.assertAlmostEqual(body_goal[1], 0.0, places=9)
        self.assertAlmostEqual(body_goal[2], 0.0, places=9)

    def test_far_detection_is_delegated_to_navigation_component(self) -> None:
        app = self.app
        app._scan_range = 0.30
        app._collect_distance = 0.18
        app._collect_bearing_deg = 5.0
        app._minimum_collect_distance = 0.07
        app._targets = target_queue()
        app._scan = Mock(
            return_value={
                "source_frame_id": "cleaner_base",
                "detections": [
                    {
                        "id": "trash-1",
                        "distance": 0.28,
                        "bearing_deg": 20.0,
                        "relative_x": 0.2631,
                        "relative_y": 0.0958,
                        "fresh": True, "observed_at_sync_ns": 1, "observation_age_ms": 0,
                    }
                ],
            }
        )
        app._set_status = Mock()
        app._publish_status = Mock()
        app._navigate_to_pose = Mock(return_value={"completed": True, "state": "succeeded"})
        app._collect_target = Mock()

        app._loop_once()

        app._navigate_to_pose.assert_called_once()
        call = app._navigate_to_pose.call_args.kwargs
        self.assertEqual(call["frame_id"], "cleaner_base")
        self.assertGreater(call["target_pose"]["position"]["x"], 0.0)
        app._collect_target.assert_not_called()
        self.assertEqual(app._set_status.call_args.kwargs["action"], "radar.navigation_done")

    def test_too_close_detection_repositions_before_collection(self) -> None:
        app = self.app
        app._scan_range = 0.30
        app._collect_distance = 0.18
        app._collect_bearing_deg = 5.0
        app._minimum_collect_distance = 0.07
        app._targets = target_queue()
        app._scan = Mock(
            return_value={
                "source_frame_id": "cleaner_base",
                "detections": [
                    {
                        "id": "trash-too-close",
                        "distance": 0.02,
                        "bearing_deg": 0.0,
                        "relative_x": 0.02,
                        "relative_y": 0.0,
                        "fresh": True, "observed_at_sync_ns": 1, "observation_age_ms": 0,
                    }
                ],
            }
        )
        app._set_status = Mock()
        app._publish_status = Mock()
        app._navigate_to_pose = Mock(return_value={"completed": True, "state": "succeeded"})
        app._collect_target = Mock()

        app._loop_once()

        app._navigate_to_pose.assert_called_once()
        goal = app._navigate_to_pose.call_args.kwargs["target_pose"]
        self.assertLess(goal["position"]["x"], 0.0)
        app._collect_target.assert_not_called()

    def test_stale_radar_detection_is_not_used_for_navigation(self) -> None:
        app = self.app
        app._scan_range = 0.30
        app._targets = target_queue()
        app._scan = Mock(
            return_value={
                "source_frame_id": "cleaner_radar",
                "detections": [
                    {"id": "stale-track", "distance": 0.20, "bearing_deg": 0.0, "fresh": False}
                ],
            }
        )
        app._set_status = Mock()
        app._navigate_to_pose = Mock()
        app._collect_target = Mock()

        app._loop_once()

        app._navigate_to_pose.assert_not_called()
        app._collect_target.assert_not_called()
        self.assertEqual(app._set_status.call_args.kwargs["action"], "radar.no_target")


if __name__ == "__main__":
    unittest.main()
