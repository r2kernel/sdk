from __future__ import annotations

import argparse
import math
import os
import sys
import threading
import time
from pathlib import Path
from typing import Any


def _tutorial_root() -> Path:
    current = Path(__file__).resolve()
    for parent in current.parents:
        if (parent / "subsystems").is_dir() and (parent / "simulator").is_dir():
            return parent
    candidates = [
        os.environ.get("R2KERNEL_TUTORIAL_ROOT"),
        str(Path(os.environ.get("R2KERNEL_HOME", "/opt/r2kernel")) / "tutorials"),
        "/opt/r2kernel/tutorials",
    ]
    for candidate in candidates:
        if not candidate:
            continue
        root = Path(candidate)
        if (root / "subsystems").is_dir() and (root / "simulator").is_dir():
            return root
    raise RuntimeError(
        "could not locate R2Kernel tutorial runtime; set R2KERNEL_TUTORIAL_ROOT or install tutorials under /opt/r2kernel/tutorials"
    )


_ROOT = _tutorial_root()
_SUPPORT_PY = _ROOT / "support" / "python"
_LIB = _ROOT / "lib"
for _path in (_SUPPORT_PY, _LIB):
    if str(_path) not in sys.path:
        sys.path.insert(0, str(_path))

from common import parse_bool_text  # noqa: E402
from runtime import (  # noqa: E402
    default_manifest_path,
    default_user_data_path,
    ensure_control_running,
    format_python_import_error,
    run_subsystem,
    wait_for_control_ready,
)

try:
    from r2kernel.wrapper.subsystem import AppSubsystem as _SubsystemImportCheck  # noqa: F401
except ModuleNotFoundError as exc:
    raise SystemExit(format_python_import_error(exc.name))

from app_base import CleanerApplicationBase  # noqa: E402
from cleaner_contract import POSE  # noqa: E402
from localization_math import planar_pose  # noqa: E402
from navigation_math import body_pose_in_radar, radar_point_in_body  # noqa: E402
from standard_types import APP_STATUS, EMPTY, pose  # noqa: E402


BODY_FRAME_ID = "cleaner_base"
RADAR_FRAME_ID = "cleaner_radar"


class RadarTargetQueue:
    """Keep a map anchor across a sweep, but retire it after prolonged loss."""

    def __init__(self, *, loss_timeout_s: float, match_radius_m: float) -> None:
        self.anchor: dict[str, Any] | None = None
        self.sequence = 0
        self.last_motion_end = 0.0
        self._loss_timeout_s = loss_timeout_s
        self._match_radius_m = match_radius_m
        self._last_seen = 0.0
        self._session_id: str | None = None

    def clear(self) -> None:
        self.anchor = None
        self.last_motion_end = time.monotonic()

    def complete_active(self) -> None:
        self.anchor = None

    def select(self, contacts: list[dict[str, Any]], *, session_id: str | None = None) -> dict[str, Any] | None:
        now = time.monotonic()
        if session_id is not None and session_id != self._session_id:
            self._session_id = session_id
            self.complete_active()
        # A long drive can span a whole sweep. Allow another sweep while
        # stationary before accepting an unrelated object as the next target.
        if self.anchor is not None and now - max(self._last_seen, self.last_motion_end) >= self._loss_timeout_s:
            self.complete_active()
        if not contacts:
            return None
        if self.anchor is None:
            contact = contacts[0]
            self.sequence += 1
            self.anchor = {"number": self.sequence, "x": contact["map_x"], "y": contact["map_y"]}
            self._last_seen = now - float(contact.get("observation_age_ms", 0.0)) / 1000.0
            return contact

        anchor = self.anchor

        def distance(contact: dict[str, Any]) -> float:
            return math.hypot(contact["map_x"] - anchor["x"], contact["map_y"] - anchor["y"])

        nearest = min(contacts, key=distance)
        if distance(nearest) > self._match_radius_m:
            return None
        # A changing ID can still describe the same stationary object; polling
        # the same observation again must not extend the loss timeout.
        observed = now - float(nearest.get("observation_age_ms", 0.0)) / 1000.0
        self._last_seen = max(self._last_seen, observed)
        return nearest


class RadarCleanerApp(CleanerApplicationBase):
    def __init__(
        self,
        *,
        name: str = "app.cleaner.radar",
        log_level: str = "INFO",
        user_data_path: str | None = None,
        manifest_path: str | None = None,
        deployment_manifest_path: str | None = None,
        auto_start: bool = False,
        scan_range: float = 0.30,
        collect_distance: float = 0.18,
        collect_bearing_deg: float = 5.0,
        loop_period: float = 0.12,
    ) -> None:
        super().__init__(
            name=name,
            log_level=log_level,
            user_data_path=user_data_path or default_user_data_path(__file__, "radar"),
            manifest_path=manifest_path or default_manifest_path(__file__, "radar_app"),
            deployment_manifest_path=deployment_manifest_path or str((_ROOT / "deployments" / "radar.deployment.yaml").resolve()),
            mode="radar",
        )
        self._auto_start = auto_start
        self._scan_range = scan_range
        self._collect_distance = collect_distance
        self._collect_bearing_deg = collect_bearing_deg
        self._minimum_collect_distance = 0.07
        self._loop_period = loop_period
        self._stop_loop = threading.Event()
        self._worker: threading.Thread | None = None
        self._progress_tick = 0
        self._targets = RadarTargetQueue(
            loss_timeout_s=self._settings["radar_lock_timeout_s"],
            match_radius_m=self._settings["radar_match_radius_m"],
        )

    def on_initialize(self) -> bool:
        if not super().on_initialize():
            return False
        self.register_procedure("start", self._start, request_type=EMPTY, response_type=APP_STATUS)
        self.register_procedure("stop", self._stop, request_type=EMPTY, response_type=APP_STATUS)
        return True

    def on_start(self) -> bool:
        if not super().on_start():
            return False
        if self._auto_start:
            self._start({})
        return True

    def on_terminate(self) -> bool:
        self._stop({})
        return super().on_terminate()

    def on_pause(self) -> bool:
        self._stop({})
        return super().on_pause()

    def on_stop(self) -> bool:
        self._stop({})
        return super().on_stop()

    def on_reset(self) -> bool:
        self._stop({})
        return super().on_reset()

    def _is_stopping(self) -> bool:
        return self._stop_loop.is_set()

    def _start(self, _params: dict[str, Any] | None) -> dict[str, Any]:
        if self._worker is not None and self._worker.is_alive():
            return self._status_payload(reason="radar.already_running")
        self._stop_loop.clear()
        self._progress_tick = 0
        self._targets.clear()
        self._worker = threading.Thread(target=self._loop, daemon=True)
        self._worker.start()
        status = self._set_status(action="radar.start", active=True)
        self._publish_status(reason="radar.start")
        return status

    def _stop(self, _params: dict[str, Any] | None) -> dict[str, Any]:
        self._stop_loop.set()
        stopped = self._safe_stop_drive()
        if self._worker is not None:
            # A worker that still waits for a reply starts nothing more. Start waits for its end.
            self._worker.join(timeout=1.0)
        if stopped:
            self._set_status(action="radar.stop", active=False)
        self._publish_status(reason="radar.stop")
        return self._status_payload(reason="radar.stop")

    def _report(self, action: str, result: dict[str, Any], *, publish: bool = True) -> None:
        """Report from the worker. After Stop, only Stop describes the App."""
        with self._status_lock:
            if self._is_stopping():
                return
            self._set_status(action=action, result=result, active=True)
        if publish:
            self._publish_status(reason=action)

    def _command(self, params: dict[str, Any] | None) -> dict[str, Any]:
        command = str((params or {}).get("command") or (params or {}).get("action") or "status").strip().lower()
        if command == "start":
            return self._start({})
        if command == "stop":
            return self._stop({})
        return self._status_payload(reason=f"radar.command.{command or 'status'}")

    def _loop(self) -> None:
        while not self._stop_loop.wait(self._loop_period):
            try:
                self._loop_once()
            except Exception as exc:
                if self._is_stopping():
                    return
                self._record_loop_error(action="radar.error", exc=exc)
                self._stop_loop.wait(0.35)

    def _status_payload_locked(self, *, reason: str) -> dict[str, Any]:
        payload = super()._status_payload_locked(reason=reason)
        payload["target_lock"] = self._targets.anchor if self._active else None
        return payload

    def _map_contacts(
        self, tracks: list[dict[str, Any]], body_radar_transform: dict[str, Any] | None,
    ) -> list[dict[str, Any]]:
        observation = self.platform.read_observations(POSE)
        value = observation["payload"]
        if value["frame_id"] != "map":
            raise ValueError("radar tracking requires a map pose")
        x, y, yaw = planar_pose(value)
        stamp = observation["observed_ns"]
        tolerance_ns = self._settings["radar_pose_tolerance_ms"] * 1_000_000
        contacts = []
        for track in tracks:
            if abs(stamp - int(track["observed_at_sync_ns"])) > tolerance_ns:
                continue
            bearing = math.radians(float(track["bearing_deg"]))
            distance = float(track["distance"])
            if not math.isfinite(distance) or distance <= 0 or not math.isfinite(bearing):
                continue
            bx, by = distance * math.cos(bearing), distance * math.sin(bearing)
            if body_radar_transform is not None:
                bx, by = radar_point_in_body(bx, by, body_radar_transform)
            contacts.append({
                **track, "body_x": bx, "body_y": by,
                "map_x": x + math.cos(yaw) * bx - math.sin(yaw) * by,
                "map_y": y + math.sin(yaw) * bx + math.cos(yaw) * by,
            })
        return contacts

    def _loop_once(self) -> None:
        scan = self._scan(max_range=self._scan_range)
        source_frame_id = scan.get("source_frame_id")
        if source_frame_id not in {BODY_FRAME_ID, RADAR_FRAME_ID}:
            raise ValueError(f"unsupported radar observation frame: {source_frame_id!r}")
        # Ignore measurements taken during motion or before localization settled.
        since_motion_ms = (time.monotonic() - self._targets.last_motion_end) * 1000
        tracks = [
            d for d in scan.get("detections", [])
            if isinstance(d, dict) and d.get("fresh") is True and d.get("observed_at_sync_ns")
            and float(d["observation_age_ms"]) + self._settings["radar_settle_ms"] < since_motion_ms
        ]
        body_radar_transform = None
        if tracks and source_frame_id == RADAR_FRAME_ID:
            body_radar_transform = self.lookup_frame_transform(BODY_FRAME_ID, RADAR_FRAME_ID)
        contacts = self._map_contacts(tracks, body_radar_transform) if tracks else []
        target = self._targets.select(contacts, session_id=scan.get("session_id"))
        if target is None:
            reason = "radar.awaiting_rescan" if self._targets.anchor else "radar.no_target"
            self._progress_tick += 1
            self._report(reason, {"scan_range": self._scan_range, "detections": len(contacts)},
                         publish=self._progress_tick % 5 == 0)
            return
        body_x, body_y = target["body_x"], target["body_y"]
        body_distance = math.hypot(body_x, body_y)
        body_bearing = math.atan2(body_y, body_x)
        if (
            self._minimum_collect_distance <= body_distance < self._collect_distance
            and abs(math.degrees(body_bearing)) < self._collect_bearing_deg
        ):
            self._collect_target(target, body_distance=body_distance)
            self._targets.last_motion_end = time.monotonic()
            return

        stand_off = max(self._collect_distance * 0.82, self._minimum_collect_distance)
        # Keep a target inside the gripper's reachable band. A signed travel is
        # intentional: targets closer than the minimum reach require the base
        # to move away before attempting collection.
        travel = body_distance - stand_off
        if self._minimum_collect_distance <= body_distance < self._collect_distance:
            travel = 0.0  # Already within reach: align the gripper by turning in place.
        body_goal_x = math.cos(body_bearing) * travel
        body_goal_y = math.sin(body_bearing) * travel
        if source_frame_id == RADAR_FRAME_ID:
            goal_x, goal_y, goal_yaw = body_pose_in_radar(
                body_goal_x, body_goal_y, body_bearing, body_radar_transform
            )
        else:
            goal_x, goal_y, goal_yaw = body_goal_x, body_goal_y, body_bearing
        goal = pose(x=goal_x, y=goal_y, yaw=goal_yaw)
        self._report("radar.navigate", {"target": target})
        try:
            navigation = self._navigate_to_pose(
                frame_id=source_frame_id,
                target_pose=goal,
                timeout_s=8.0,
            )
        finally:
            self._targets.last_motion_end = time.monotonic()
        if not bool(navigation.get("completed")):
            if str(navigation.get("state") or "") != "canceled":
                self._report("radar.navigation_failed", {"target": target, "navigation": navigation})
            return
        # Navigation changes the target geometry. Collect only after the next
        # radar observation confirms the updated distance and bearing.
        self._report("radar.navigation_done", {"target_id": target.get("id"), "navigation": navigation})

    def _collect_target(self, target: dict[str, Any], *, body_distance: float) -> None:
        self._report("radar.collect", {"target": target})
        steps: list[dict[str, Any]] = []
        extension = max(0.0, min((body_distance - 0.08) / 0.18, 1.0))
        try:
            opened = self._open_gripper()
            self._require_action(opened, field="opened", stage="gripper_open")
            steps.append({"name": "gripper_open", "state": "done", "detail": opened})

            reached = self._extend_arm(extension)
            steps.append({"name": "reach", "state": "done", "detail": reached})
            time.sleep(0.08)

            closed = self._close_gripper()
            self._require_action(closed, field="closed", stage="gripper_close")
            steps.append({"name": "gripper_close", "state": "done", "detail": closed})
            time.sleep(0.08)

            retracted = self._shrink_arm(0.0)
            steps.append({"name": "retract", "state": "done", "detail": retracted})
            time.sleep(0.08)

            burned = self._burn()
            self._require_action(burned, field="fired", stage="burn")
            steps.append({"name": "burn", "state": "done", "detail": burned})
        except Exception as exc:
            if self._is_stopping():
                return  # Stop has ended this step, and the arm stays where it is.
            failure = {
                "collected": False,
                "target": target,
                "steps": steps,
                "error": str(exc),
                "error_type": type(exc).__name__,
            }
            try:
                self._shrink_arm(0.0)
            except Exception:
                pass
            self._stop_loop.set()
            stopped = self._safe_stop_drive()
            self._set_status(action="radar.fault", result=failure, active=not stopped)
            self._publish_status(reason="radar.fault")
            return

        result = {"collected": True, "target": target, "steps": steps}
        self._targets.complete_active()
        self._report("radar.collect_done", result)

    @staticmethod
    def _require_action(result: Any, *, field: str, stage: str) -> None:
        if not isinstance(result, dict) or not bool(result.get(field)):
            raise RuntimeError(f"{stage} failed: {result!r}")


def main() -> int:
    parser = argparse.ArgumentParser(description="Run the robot cleaner radar app.")
    parser.add_argument("--name", default="app.cleaner.radar", help="Subsystem name.")
    parser.add_argument("--log-level", default="INFO", help="Logger level.")
    parser.add_argument("--auto-start", nargs="?", const="true", default="false", help="Start the cleaning loop immediately.")
    parser.add_argument("--scan-range", type=float, default=0.30, help="Trash detection range for 360 degree scans.")
    parser.add_argument("--collect-distance", type=float, default=0.18, help="Distance threshold used to collect detected trash.")
    parser.add_argument("--collect-bearing-deg", type=float, default=5.0, help="Bearing threshold used to collect detected trash.")
    parser.add_argument("--loop-period", type=float, default=0.12, help="Radar decision-loop period in seconds.")
    parser.add_argument("--manifest", default=None, help="Path to this subsystem manifest.")
    parser.add_argument("--deployment-manifest", default=None, help="Path to the deployment binding manifest.")
    parser.add_argument("--user-data-path", default=None, help="Path to userdata directory.")
    args = parser.parse_args()
    os.environ.setdefault("R2KERNEL_CONTRACT_SPEC_ROOTS", str(Path(__file__).resolve().parent / "spec"))

    ensure_control_running()
    wait_for_control_ready()
    instance = RadarCleanerApp(
        name=args.name,
        log_level=args.log_level,
        user_data_path=args.user_data_path,
        manifest_path=args.manifest,
        deployment_manifest_path=args.deployment_manifest,
        auto_start=parse_bool_text(args.auto_start),
        scan_range=args.scan_range,
        collect_distance=args.collect_distance,
        collect_bearing_deg=args.collect_bearing_deg,
        loop_period=args.loop_period,
    )
    run_subsystem(instance)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
