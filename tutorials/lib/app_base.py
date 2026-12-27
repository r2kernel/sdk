from __future__ import annotations

import threading
import time
import uuid
from collections.abc import Callable
from typing import Any

from cleaner_contract import (
    ANGULAR_SCALE, ARM, DISPOSE, DRIVE, GRIPPER, LINEAR_SCALE, NAVIGATE,
    PLATFORM_ID, SCAN, app_key, load_settings,
)
from common import APP_STATUS_TOPIC, WORLD_EVENT_SIZE, clamp, decode_json_text, json_payload
from r2kernel.platform import PlatformClient, PlatformError
from r2kernel.wrapper.subsystem import AppSubsystem
from standard_types import APP_STATUS, EMPTY, twist


APP_STATUS_EVENT_MAX_BYTES = 896
RUNNING = frozenset({"queued", "running"})
# The Executor may have accepted the request: its reply is lost, or it cannot write its ledger.
UNKNOWN_OUTCOME = {"transport_error", "unavailable"}


class RadarObserver:
    """Publish immutable snapshots without blocking control or gripper operations."""

    def __init__(self, query: Callable[[], dict[str, Any]], on_sample: Callable[[], None]) -> None:
        self._query = query
        self._on_sample = on_sample
        self._lock = threading.Lock()
        self._stop = threading.Event()
        self._thread = None
        self._sample = None
        self._received = 0.0
        self._error = None

    def start(self) -> None:
        if self._thread and self._thread.is_alive():
            return
        self._stop.clear()
        self._thread = threading.Thread(target=self._poll, name="radar-observer", daemon=True)
        self._thread.start()

    def stop(self) -> None:
        self._stop.set()
        if self._thread:
            self._thread.join()
            self._thread = None
        with self._lock:
            self._sample = self._error = None

    def _poll(self) -> None:
        while not self._stop.is_set():
            try:
                sample = self._query()
            except Exception as exc:
                with self._lock:
                    self._error = str(exc)[:160]
            else:
                with self._lock:
                    previous = self._sample or {}
                    changed = (sample.get("session_id"), sample.get("sample_id")) != (
                        previous.get("session_id"), previous.get("sample_id")
                    )
                    self._sample, self._received, self._error = sample, time.monotonic(), None
                if changed and not self._stop.is_set():
                    self._on_sample()
            self._stop.wait(0.08)

    def status(self) -> dict[str, Any]:
        with self._lock:
            sample = self._sample or {}
            return {"sample_id": sample.get("sample_id"), "sampled_at_ns": sample.get("sampled_at_ns"),
                    "error": self._error}

    def latest(self, now_ns: int) -> dict[str, Any]:
        with self._lock:
            sample, received, error = self._sample, self._received, self._error
        if error or not sample or time.monotonic() - received > 0.7:
            raise RuntimeError(error or "waiting for radar snapshot")
        stamp = sample.get("sampled_at_ns")
        if not stamp or not 0 <= now_ns - stamp <= 900_000_000:
            raise RuntimeError("waiting for a current radar sector")
        detections = []
        for item in sample["detections"]:
            age_ms = (now_ns - item["observed_at_sync_ns"]) / 1e6
            detections.append({**item, "observation_age_ms": age_ms,
                               "fresh": 0 <= age_ms <= sample["freshness_ms"]})
        return {**sample, "detections": detections}


class CleanerApplicationBase(AppSubsystem):
    def __init__(
        self,
        *,
        name: str,
        log_level: str,
        user_data_path: str,
        manifest_path: str,
        deployment_manifest_path: str,
        mode: str,
    ) -> None:
        super().__init__(
            name=name,
            log_level=log_level,
            user_data_path=user_data_path,
            manifest_path=manifest_path,
            deployment_manifest_path=deployment_manifest_path,
        )
        self._observer = (
            RadarObserver(lambda: self._query_radar(max_range=self._scan_range), self._publish_radar_sample)
            if mode in {"radar", "learned_radar"}
            else None
        )
        self._mode = mode
        self._status_lock = threading.RLock()
        self._last_action = "boot"
        self._last_result: dict[str, Any] = {}
        self._active = False
        self._settings = load_settings()
        self._platform_lock = threading.RLock()
        self._client: PlatformClient | None = None
        self._lease: dict | None = None
        # Request keys of tasks whose end is not known. Stop has to end every one of them.
        self._open_tasks: set[str] = set()
        self._stopped_at = 0.0

    @property
    def platform(self) -> PlatformClient:
        # Control can finish binding after initialization. Discover on first use.
        with self._platform_lock:
            if self._client is None:
                self._client = PlatformClient.from_subsystem(
                    self, "platform", platform_id=PLATFORM_ID, key_id=self.name, secret=app_key(self.name),
                )
            return self._client

    def on_initialize(self) -> bool:
        self._client = None
        self._lease = None
        self._open_tasks.clear()
        self.register_event_publish(topic=APP_STATUS_TOPIC, type="bytes", size=WORLD_EVENT_SIZE, priority=5, queue_depth=4)
        self.register_procedure("status", self._procedure_status, request_type=EMPTY, response_type=APP_STATUS)
        return True

    def on_start(self) -> bool:
        self.start_event_transport()
        self.start_procedure_server()
        self._publish_status(reason="start")
        if self._observer:
            self._observer.start()
        return True

    def on_terminate(self) -> bool:
        if self._observer:
            self._observer.stop()
        stopped = self._safe_stop_drive()
        self.stop_procedure_server()
        self.stop_event_transport()
        return stopped

    def _end_operation(self, action: str) -> bool:
        """False without a confirmed stop. The App then stays reachable, so that Stop can be tried again."""
        stopped = self._safe_stop_drive()
        if stopped:
            if self._observer:
                self._observer.stop()
            self.stop_procedure_server()
            self._set_status(action=f"{self._mode}.{action}", active=False)
        self._publish_status(reason=f"{self._mode}.{action}")
        return stopped

    def on_reset(self) -> bool:
        return self._end_operation("reset")

    def on_pause(self) -> bool:
        return self._end_operation("pause")

    def on_stop(self) -> bool:
        return self._end_operation("stop")

    def on_resume(self) -> bool:
        self.start_event_transport()
        self.start_procedure_server()
        self._set_status(action=f"{self._mode}.resume", active=False)
        self._publish_status(reason=f"{self._mode}.resume")
        if self._observer:
            self._observer.start()
        return True

    def _procedure_status(self, _params: dict[str, Any] | None) -> dict[str, Any]:
        return self._status_payload(reason="procedure.status")

    def _set_status(self, *, action: str, result: dict[str, Any] | None = None, active: bool | None = None) -> dict[str, Any]:
        with self._status_lock:
            self._last_action = action
            if result is not None:
                self._last_result = result
            if active is not None:
                self._active = active
            return self._status_payload_locked(reason=action)

    def _status_payload(self, *, reason: str) -> dict[str, Any]:
        with self._status_lock:
            return self._status_payload_locked(reason=reason)

    def _status_payload_locked(self, *, reason: str) -> dict[str, Any]:
        return {
            "kind": "robot_cleaner.app",
            "topic": APP_STATUS_TOPIC,
            "subsystem": self.name,
            "mode": self._mode,
            "active": self._active,
            "last_action": self._last_action,
            "perception": self._observer.status() if self._observer else None,
            "last_result": self._last_result,
            "reason": reason,
            "ts": self.now_ns(),
        }

    def _publish_radar_sample(self) -> None:
        # The action worker may be waiting on navigation or the gripper.
        # Report new observations without changing its action or target lock.
        try:
            with self._status_lock:
                if self._active:
                    self._publish_status(reason="radar.sample")
        except Exception as exc:
            self.logger.warning("Radar", f"could not publish observation status: {exc}")

    def _publish_status(self, *, reason: str) -> dict[str, Any]:
        payload = self._status_payload(reason=reason)
        event_payload = json_payload(payload)
        if len(event_payload) > APP_STATUS_EVENT_MAX_BYTES:
            payload = {
                **payload,
                "last_result": {
                    "detail": "result omitted from event; call the status procedure for the full value",
                    "encoded_bytes": len(event_payload),
                },
            }
            event_payload = json_payload(payload)
        self.publish_event(topic=APP_STATUS_TOPIC, value=event_payload, timestamp=payload["ts"])
        return payload

    def _is_stopping(self) -> bool:
        """An App with a worker answers True from its Stop on, so that the worker starts nothing more."""
        return False

    def _safe_stop_drive(self) -> bool:
        """End every task and the drive session of this App. True only when the platform has confirmed it."""
        try:
            with self._platform_lock:
                try:
                    self._stop_tasks()
                finally:
                    self._stop_drive()
            return True
        except Exception as exc:
            self.logger.error("Platform", f"the stop is not confirmed: {exc}")
            self._set_status(
                action="drive.stop_failed",
                result={"error": str(exc), "error_type": type(exc).__name__},
                active=True,
            )
            return False

    def _ask(self, call, *args, **kwargs):
        """Repeat a request until its reply arrives, or until the resource is free.

        Only for requests that change nothing more when they are repeated.
        """
        deadline = time.monotonic() + self._settings["stop_timeout_s"]
        while True:
            try:
                return call(*args, **kwargs)
            except (PlatformError, TimeoutError, ConnectionError) as exc:
                code = getattr(exc, "code", "transport_error")
                if code not in {*UNKNOWN_OUTCOME, "resource_busy"} or time.monotonic() >= deadline:
                    raise
            time.sleep(self._settings["task_poll_ms"] / 1000)

    def _stop_tasks(self) -> None:
        """Cancel what may still run, also when its last reply was lost, and wait for its end."""
        if not self._open_tasks:
            return
        client = self.platform
        deadline = time.monotonic() + self._settings["stop_timeout_s"]
        items, failure = {}, None
        # Every device gets its cancel before the App waits for any of them.
        for key in tuple(self._open_tasks):
            try:
                item = self._ask(client.get_task, request_key=key)
                if item and not item["cancel_requested"]:
                    item = self._ask(client.cancel_task, item["task_id"])
                items[key] = item
            except Exception as exc:
                failure = failure or exc
        for key, item in items.items():
            # The Executor itself ends a navigation with an unknown outcome. The arm and the
            # incinerator need the operator then.
            while item and (item["state"] in RUNNING
                            or item["action_id"] == NAVIGATE and item["state"] == "reconciliation_required"):
                if time.monotonic() >= deadline:
                    failure = failure or RuntimeError(f"{item['action_id']} has not ended ({item['state']})")
                    break
                time.sleep(self._settings["task_poll_ms"] / 1000)
                item = self._ask(client.get_task, request_key=key)
            else:
                self._open_tasks.discard(key)
        if failure:
            raise failure

    def _record_loop_error(self, *, action: str, exc: Exception) -> None:
        self._safe_stop_drive()
        self._set_status(
            action=action,
            result={"error": str(exc), "error_type": type(exc).__name__},
            active=True,
        )
        self._publish_status(reason=action)

    def _drive(
        self,
        *,
        linear: float = 0.0,
        lateral: float = 0.0,
        angular: float = 0.0,
        vx: float | None = None,
        vy: float | None = None,
        wz: float | None = None,
    ) -> dict:
        reference = twist(
            linear_x=LINEAR_SCALE * clamp(float(linear if vx is None else vx), -1.0, 1.0),
            linear_y=LINEAR_SCALE * clamp(float(lateral if vy is None else vy), -1.0, 1.0),
            angular_z=ANGULAR_SCALE * clamp(float(angular if wz is None else wz), -1.0, 1.0),
        )
        asked_at = time.monotonic()
        with self._platform_lock:
            if asked_at < self._stopped_at:
                # This command waited here while a later stop went first. It must not undo that stop.
                return {"accepted": False, "reason": "stopped", "applied_twist": twist()}
            client = self.platform
            try:
                if self._lease is None or self.now_ns() >= self._lease["expires_ns"]:
                    self._lease = client.open_session(
                        DRIVE, request_key=uuid.uuid4().hex, ttl_ms=self._settings["drive_lease_ms"],
                    )
                self._lease = client.update_session(
                    self._lease["session_id"], {"twist": reference, "source": self.name},
                    sequence=self._lease["sequence"] + 1,
                )
            except PlatformError as exc:
                if exc.code == "generation_changed":
                    # Refresh the generation on the same ledger for the next
                    # command. An old reference must never cross a restart.
                    self._lease = None
                    self._ask(client.describe_catalog)
                raise
            applied = client.read_observations(DRIVE)["payload"]["applied_twist"]
            # The frontend compares normalized joystick/model output with the actual readback.
            return {"accepted": True, "applied_twist": twist(
                linear_x=clamp(applied["linear"]["x"] / LINEAR_SCALE, -1.0, 1.0),
                linear_y=clamp(applied["linear"]["y"] / LINEAR_SCALE, -1.0, 1.0),
                angular_z=clamp(applied["angular"]["z"] / ANGULAR_SCALE, -1.0, 1.0),
            )}

    def _stop_drive(self) -> dict:
        asked_at = time.monotonic()
        with self._platform_lock:
            try:
                if self._lease is not None:
                    self._close_drive()
            except PlatformError as exc:
                if exc.code not in {"generation_changed", "not_found"}:
                    raise
                # The Executor has restarted and ends the old session itself. It grants a new one
                # only after the drive has confirmed that stop.
                self._ask(self.platform.describe_catalog)
                self._lease = self._ask(self.platform.open_session, DRIVE, request_key=uuid.uuid4().hex,
                                        ttl_ms=self._settings["drive_lease_ms"])
                self._close_drive()
            finally:
                self._stopped_at = asked_at
            return {"accepted": True, "reason": "stopped", "applied_twist": twist()}

    def _close_drive(self) -> None:
        session_id = self._lease["session_id"]
        result = self._ask(self.platform.close_session, session_id)
        deadline = time.monotonic() + self._settings["drive_lease_ms"] / 1000
        while result["state"] == "closing" and time.monotonic() < deadline:
            # Only the executor retries a stop. The App waits for its confirmation.
            time.sleep(self._settings["task_poll_ms"] / 1000)
            result = self._ask(self.platform.get_session, session_id)
        if result["state"] not in {"closed", "expired"}:
            raise RuntimeError(f"Drive stop unconfirmed ({result['state']})")
        self._lease = None

    def _task(self, action: str, payload: dict, *, timeout_s=None) -> dict:
        """Submit once. An ambiguous reply permits a lookup by key, never another effect."""
        client = self.platform
        key = uuid.uuid4().hex
        deadline = time.monotonic() + (timeout_s or self._settings["task_timeout_s"])
        with self._platform_lock:
            # Stop needs this lock too, so nothing can start behind its back.
            if self._is_stopping():
                raise RuntimeError(f"{action} not started: the App is stopping")
            self._open_tasks.add(key)
            try:
                item = client.submit_task(action, payload, request_key=key)
            except (PlatformError, TimeoutError, ConnectionError) as exc:
                if getattr(exc, "code", "transport_error") not in UNKNOWN_OUTCOME:
                    self._open_tasks.discard(key)
                    raise
                item = self._ask(client.get_task, request_key=key)
                if item is None:
                    raise RuntimeError(f"Unconfirmed {action}, check request key {key}") from exc
        task_id = item["task_id"]
        while item["state"] in RUNNING:
            if time.monotonic() >= deadline:
                client.cancel_task(task_id)
                raise TimeoutError(f"{action} timed out, cancellation requested for {task_id}")
            time.sleep(self._settings["task_poll_ms"] / 1000)
            item = self._ask(client.get_task, task_id=task_id)
            if item is None:
                raise RuntimeError(f"Unknown {action} task {task_id}")
        state = item["state"]
        if state != "reconciliation_required":
            self._open_tasks.discard(key)
        if action == NAVIGATE and state in {"failed", "canceled"}:
            return {"completed": False, "state": state, "task_id": task_id, "detail": item.get("error", state)}
        if state != "succeeded":
            raise RuntimeError(f"{action} task {task_id} {state}: {item.get('error', '')}")
        return {**item["result"], "task_id": task_id, "state": state}

    def _navigate_to_pose(
        self, *, frame_id: str, target_pose: dict[str, Any], timeout_s: float = 10.0,
    ) -> dict[str, Any]:
        return self._task(NAVIGATE, {"frame_id": frame_id, "target_pose": target_pose}, timeout_s=timeout_s)

    def _scan(self, *, max_range: float = 0.30) -> dict[str, Any]:
        if self._observer:
            return self._observer.latest(self.now_ns())
        return self._query_radar(max_range=max_range)

    def _query_radar(self, *, max_range: float) -> dict[str, Any]:
        item = self.platform.read_observations(SCAN)
        result, wrapped = decode_json_text(item["payload"])
        if not wrapped or not isinstance(result.get("detections"), list):
            raise RuntimeError("Invalid Cleaner scan observation")
        return {
            "sample_id": result.get("sample_id"),
            "sampled_at_ns": result.get("sampled_at_ns"),
            "session_id": result.get("session_id"),
            "freshness_ms": result.get("freshness_ms", 250),
            "detections": [d for d in result["detections"] if float(d["distance"]) <= max_range],
            "source_frame_id": result["source_frame_id"],
        }

    def _open_gripper(self) -> dict:
        return {"opened": self._task(GRIPPER, {"value": False})["value"]}

    def _close_gripper(self) -> dict:
        return {"closed": self._task(GRIPPER, {"value": True})["value"]}

    def _extend_arm(self, extension: float = 1.0) -> dict:
        return self._move_arm(extension)

    def _shrink_arm(self, extension: float = 0.0) -> dict:
        return self._move_arm(extension)

    def _stow_arm(self) -> dict:
        return self._move_arm(0.0)

    def _move_arm(self, extension: float) -> dict:
        target = clamp(float(extension), 0.0, 1.0)
        if self._task(ARM, {"value": target})["value"] is not True:
            raise RuntimeError("Arm target unconfirmed")
        return {"completed": True, "extension": target}

    def _burn(self) -> dict:
        return {"fired": self._task(DISPOSE, {})["value"]}
