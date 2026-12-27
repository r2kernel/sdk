"""Translate Cleaner Actions into the deployed Components' native contracts."""
from __future__ import annotations

import math
import threading
import time
from typing import Any

from cleaner_contract import ANGULAR_SCALE, ARM, DISPOSE, DRIVE, GRIPPER, LINEAR_SCALE, NAVIGATE, POSE, SCAN
from common import clamp, decode_json_text, encode_json_text, response_ok
from r2kernel.platform import Observation, Outcome, PlatformError
from standard_types import (
    BOOL,
    COMMAND_ACK,
    EMPTY,
    JSON_TEXT,
    MOBILE_BASE_STATE,
    MOVE_J_ARGS,
    NAVIGATE_TO_POSE_REQUEST,
    STOP_REQUEST,
    VELOCITY_COMMAND,
    twist,
)


# A silent device must not use up the time in which the others need their stop.
STOP_CALL_MS = 300
# A gripper command arrives within 1 s, or not at all. The gateway then accepts it for 1 s.
GRIPPER_COMMAND_S = 2.0


def _result(response: dict[str, Any], endpoint: str) -> Any:
    """Only the decoded response can confirm a write. Never echo the request as its result."""
    if not isinstance(response, dict):
        raise RuntimeError(f"{endpoint} returned no response")
    transport = response.get("transport") or {}
    if not isinstance(transport, dict):
        raise RuntimeError(f"{endpoint} returned an invalid transport response")
    error = response.get("error_message") or response.get("error_code") or transport.get("error")
    if (error or not response_ok(response) or response.get("ok") is not True
            or transport.get("ok") is False or transport.get("timeout")):
        raise RuntimeError(f"{endpoint} failed: {error or 'transport unavailable'}")
    return response.get("result")


def _scaled_twist(value: dict[str, Any], linear_scale: float, angular_scale: float) -> dict[str, Any]:
    linear, angular = value["linear"], value["angular"]
    if linear["z"] or angular["x"] or angular["y"]:
        raise ValueError("The Cleaner base supports only x, y and yaw")
    if not all(math.isfinite(v) for v in (linear["x"], linear["y"], angular["z"])):
        raise ValueError("The Cleaner base requires finite velocities")
    return twist(
        linear_x=linear["x"] * linear_scale,
        linear_y=linear["y"] * linear_scale,
        angular_z=angular["z"] * angular_scale,
    )


class CleanerProvider:
    """The Executor serializes calls here. Pose events arrive on a separate thread."""

    def __init__(self, node, *, drive_validity_ms: float = 500.0, scan_range_m: float = 0.30) -> None:
        if not 0 < drive_validity_ms <= 500 or not 0.05 <= scan_range_m <= 2.0:
            raise ValueError("Drive validity or scan range outside Cleaner limits")
        self._node = node
        self._drive_validity_ns = int(drive_validity_ms * 1_000_000)
        self._scan_range_m = scan_range_m
        self._last_tick_ns: int | None = None
        self._drive_revision = 0
        self._pose: Observation | None = None
        self._pose_lock = threading.Lock()
        # Pin queries and cancellations to the target that accepted each Operation.
        self._operations: dict[str, tuple[str, str]] = {}
        # Until then a gripper command can still take effect, also one from before a restart.
        self._gripper_settled = time.monotonic() + GRIPPER_COMMAND_S

    def _call(self, binding, procedure, request_type, response_type, params=None, *, timeout_ms=1000):
        response = self._node.call_bound_procedure(
            binding=binding,
            procedure=procedure,
            params=params or {},
            request_type=request_type,
            response_type=response_type,
            timeout_ms=timeout_ms,
        )
        result = _result(response, procedure)
        if response_type == BOOL and (not isinstance(result, dict) or type(result.get("value")) is not bool):
            raise RuntimeError(f"{procedure} Procedure returned no boolean value")
        if not isinstance(result, dict):
            raise RuntimeError(f"{procedure} returned no result")
        return result

    def on_pose(self, value, timestamp, _timing=None):
        if not isinstance(value, dict) or value.get("frame_id") != "map":
            return
        with self._pose_lock:
            if self._pose is None or timestamp > self._pose.observed_ns:
                self._pose = Observation(value, timestamp, 1 if self._pose is None else self._pose.revision + 1)

    def observe(self, action_id, instance_id):
        if instance_id:
            raise PlatformError("invalid_argument", "Cleaner has one instance per observation")
        if action_id == POSE:
            with self._pose_lock:
                if self._pose is None:
                    raise PlatformError("observation_unavailable")
                return self._pose
        if action_id == SCAN:
            request = encode_json_text({
                "mode": "radar", "max_range": self._scan_range_m, "fov_deg": 30.0, "visualize": True,
            })
            result = self._call("perception", "scan", JSON_TEXT, JSON_TEXT, request)
            snapshot, wrapped = decode_json_text(result)
            if not wrapped or not snapshot.get("source_frame_id") or not isinstance(snapshot.get("detections"), list):
                raise PlatformError("observation_unavailable")
            # The per-sector history is diagnostic and can exceed a Platform reply.
            snapshot.pop("coverage", None)
            return Observation(
                encode_json_text(snapshot),
                snapshot.get("sampled_at_ns") or 0,
                snapshot.get("sample_id") or 0,
            )
        if action_id == DRIVE:
            state = self._call("mobility", "get_status", EMPTY, MOBILE_BASE_STATE)
            if "applied_twist" in state:
                state["applied_twist"] = _scaled_twist(state["applied_twist"], LINEAR_SCALE, ANGULAR_SCALE)
            return Observation(state, self._node.now_ns(), self._drive_revision)
        raise PlatformError("unsupported")

    def update_session(self, action_id, session_id, payload, sequence, expires_ns):
        if action_id != DRIVE:
            raise PlatformError("unsupported")
        # The public reference is in SI units. Only component.mobile accepts normalized axes.
        command = _scaled_twist(payload["twist"], 1.0 / LINEAR_SCALE, 1.0 / ANGULAR_SCALE)
        now = self._node.now_ns()
        until = min(expires_ns, now + self._drive_validity_ns)
        if until <= now:
            raise PlatformError("stale_reference")
        # Match the mobile controller's initial period and elapsed-time bounds. The absolute
        # expiry propagates all the way to the gateway even if the Executor stops ticking.
        period_ms = 160.0 if self._last_tick_ns is None else clamp((now - self._last_tick_ns) / 1e6, 20.0, 500.0)
        response = self._node.transact_bound_control(
            binding="mobility",
            topic="velocity_command",
            type="bytes",
            value={"twist": command, "source": self._node.name, "sequence": sequence},
            period_ms=period_ms,
            deadline_ms=(until - now) / 1e6,
            last_tick_ns=self._last_tick_ns,
            request_type=VELOCITY_COMMAND,
            response_type=COMMAND_ACK,
            timing={"generated_at_sync_ns": now, "valid_until_sync_ns": until, "late_policy": "reject"},
        )
        ack = _result(response, "velocity_command")
        if (not isinstance(ack, dict) or ack.get("accepted") is not True
                or ack.get("deadline_missed") or self._node.now_ns() >= until):
            raise RuntimeError("Drive reference unconfirmed")
        self._last_tick_ns = now
        self._drive_revision += 1

    def _stop_drive(self):
        ack = self._call("mobility", "stop", STOP_REQUEST, COMMAND_ACK)
        if ack.get("accepted") is not True or ack.get("deadline_missed"):
            raise RuntimeError("Drive stop unconfirmed")
        self._last_tick_ns = None
        self._drive_revision += 1

    def expire_session(self, action_id, session_id):
        if action_id != DRIVE:
            raise PlatformError("unsupported")
        self._stop_drive()

    def start(self, action_id, task_id, payload):
        if action_id == DISPOSE:
            result = self._call("incinerator", "trigger", EMPTY, BOOL, timeout_ms=1500)
            if not result["value"]:
                # The output is confirmed off, so nothing keeps the incinerator reserved. The
                # caller decides about another pulse, because the material may have burned.
                return Outcome("failed", result=result, error="pulse_incomplete")
            return Outcome("succeeded", result=result)
        if action_id == GRIPPER:
            closed = payload["value"]
            self._gripper_settled = time.monotonic() + GRIPPER_COMMAND_S
            result = self._call("gripper", "close" if closed else "open", EMPTY, "msg.core.common.result.v1/Result")
            if result.get("success") is not True:
                return Outcome("reconciliation_required", error="gripper_unconfirmed")
            return self._gripper_readback(closed)
        if action_id == NAVIGATE:
            binding, operation, request_type = "navigation", "navigate_to_pose", NAVIGATE_TO_POSE_REQUEST
            params = payload
        elif action_id == ARM:
            extension = payload["value"]
            if not 0.0 <= extension <= 1.0:
                return Outcome("failed", error="invalid_extension")
            binding, operation, request_type = "manipulation", "move_j", MOVE_J_ARGS
            params = {
                "waypoints": [{
                    "q": {"names": ["arm_extension"], "values": [extension]},
                    "radius": 0.0, "vel": 1.0, "cornering_vel": 0.0, "acc": 1.0,
                }],
                "finish_mode": "stop",
            }
        else:
            raise PlatformError("unsupported")
        started = self._node.start_bound_operation(
            binding=binding, operation=operation, params=params, request_type=request_type,
            timeout_ms=1500, return_details=True,
        )
        self._operations[task_id] = (started["target"], started["operation_id"])
        return Outcome("running")

    def _gripper_readback(self, closed):
        # The gateway's output is True for open, False for closed.
        settled = time.monotonic() >= self._gripper_settled
        readback = self._call("gripper", "get_gripper_state", EMPTY, BOOL)
        if readback["value"] != closed:
            return Outcome("succeeded", result={"value": True})
        # The command had no effect, for example because the gateway restarted. It cannot move the
        # gripper later any more, so nothing keeps it reserved.
        return Outcome("failed" if settled else "reconciliation_required", error="gripper_readback_mismatch")

    def inspect(self, action_id, task_id, payload, *, timeout_ms=1000):
        if task_id not in self._operations:
            return Outcome("reconciliation_required", error="operation_unknown")
        target, operation_id = self._operations[task_id]
        query = self._node.query_operation(target=target, operation_id=operation_id, timeout_ms=timeout_ms)
        if query.get("ok") is not True or query.get("operation_id") != operation_id:
            return Outcome("reconciliation_required", error="operation_unconfirmed")
        state = query["state"]
        if state not in {"succeeded", "canceled", "rejected", "failed"}:
            return Outcome("running")
        if action_id == NAVIGATE:
            # The navigator's own stop is best effort. Keep the drive reserved until ACK.
            self._stop_drive()
        result = query.get("result") or {}
        if state in {"succeeded", "canceled"} and result.get("completed") is True:
            outcome = Outcome("succeeded", result=result if action_id == NAVIGATE else {"value": True})
        elif state == "canceled":
            outcome = Outcome("canceled")
        elif action_id == ARM and state != "rejected":
            # A lost servo reply is indistinguishable from a lost command.
            outcome = Outcome("reconciliation_required", error="arm_unconfirmed")
        else:
            outcome = Outcome("failed", error=f"{query.get('operation', 'operation')}_failed")
        del self._operations[task_id]
        return outcome

    def cancel(self, action_id, task_id, payload):
        if task_id in self._operations:
            target, operation_id = self._operations[task_id]
            self._node.cancel_operation(target=target, operation_id=operation_id, timeout_ms=STOP_CALL_MS)
        # Cancellation acceptance alone does not establish that motion stopped.
        return self.inspect(action_id, task_id, payload, timeout_ms=STOP_CALL_MS)

    def reconcile(self, action_id, task_id, payload):
        # Only inspect or stop existing work. In particular, never replay an uncertain pulse.
        if action_id == GRIPPER:
            # The device reports its output, so this also answers for a task from before a restart.
            return self._gripper_readback(payload["value"])
        if action_id == NAVIGATE:
            return self._reconcile_navigation(task_id, payload)
        if task_id in self._operations:
            return self.inspect(action_id, task_id, payload, timeout_ms=STOP_CALL_MS)
        return Outcome("reconciliation_required", error="manual_reconciliation_required")

    def _reconcile_navigation(self, task_id, payload):
        """A lost reply or a restart leaves no operation ID to ask for. The navigator has one goal
        at most, so it can be stopped without an ID. The drive is free after both confirmations."""
        try:
            outcome = self.inspect(NAVIGATE, task_id, payload, timeout_ms=STOP_CALL_MS)
            if outcome.state != "reconciliation_required":
                return outcome
        except Exception:
            pass  # The navigator may have restarted. The stop below does not need its answer.
        try:
            if not self._call("navigation", "cancel_navigation", EMPTY, BOOL, timeout_ms=STOP_CALL_MS)["value"]:
                raise RuntimeError("Navigation is still active")
            self._stop_drive()
        except Exception:
            # Every tick tries again. The drive stays reserved until then.
            return Outcome("reconciliation_required", error="navigation_stop_unconfirmed")
        self._operations.pop(task_id, None)
        return Outcome("failed", error="navigation_unconfirmed")
