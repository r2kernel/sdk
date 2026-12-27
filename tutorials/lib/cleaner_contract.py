"""Cleaner-specific Action names, simulation units and single-user demo credentials."""
from __future__ import annotations

import math
import os
from pathlib import Path
import secrets
import stat
import tempfile

import yaml

from r2kernel.platform import Grant, Limits


PLATFORM_ID = "tutorial.robot_cleaner.cleaner_2d.v1"
DRIVE = "action.mobility.drive_reference.v1"
NAVIGATE = "action.tutorial.cleaner.navigate.v1"
ARM = "action.tutorial.cleaner.arm.v1"
GRIPPER = "action.tutorial.cleaner.gripper.v1"
DISPOSE = "action.tutorial.cleaner.dispose.v1"
SCAN = "action.tutorial.cleaner.scan.v1"
POSE = "action.tutorial.cleaner.pose.v1"

# Convert the arena's normalized joystick and model values at the SI boundary.
LINEAR_SCALE = 0.36
ANGULAR_SCALE = math.radians(150.0)

# Server policy is independent of client-supplied requirements.
_APPS = {
    "app.cleaner.teleop": {ARM, GRIPPER, DISPOSE, DRIVE},
    "app.cleaner.radar": {ARM, GRIPPER, DISPOSE, NAVIGATE, SCAN, POSE},
    "app.cleaner.learned_radar": {ARM, GRIPPER, DISPOSE, DRIVE, SCAN, POSE},
}


def load_settings() -> dict:
    path = Path(__file__).resolve().parents[1] / "config" / "cleaner_platform.yaml"
    settings = yaml.safe_load(path.read_text(encoding="utf-8"))
    for field in ("drive_lease_ms", "drive_validity_ms", "executor_period_ms", "task_poll_ms",
                  "radar_settle_ms", "radar_pose_tolerance_ms"):
        if type(settings[field]) is not int or settings[field] <= 0:
            raise ValueError(f"{path}: {field} must be a positive integer")
    if not (settings["drive_validity_ms"] <= 500
            and settings["drive_validity_ms"] < settings["drive_lease_ms"] <= Limits().max_lease_ms):
        raise ValueError(f"{path}: require device validity <= 500 ms and shorter than the drive lease")
    if not 0.05 <= settings["scan_range_m"] <= 2.0:
        raise ValueError(f"{path}: scan_range_m must be between 0.05 and 2.0")
    if not 0 < settings["task_timeout_s"] < math.inf or type(settings["allow_simulated_disposal"]) is not bool:
        raise ValueError(f"{path}: invalid task timeout or disposal policy")
    for field in ("radar_lock_timeout_s", "radar_match_radius_m", "learned_match_radius_m", "learned_survey_s",
                  "stop_timeout_s"):
        if type(settings[field]) not in (int, float) or not 0 < settings[field] < math.inf:
            raise ValueError(f"{path}: {field} must be finite and positive")
    return settings


def app_key(app: str, *, provision: bool = False) -> bytes:
    """A shared OS user is the trust boundary for this local simulation."""
    if app not in _APPS:
        raise ValueError(f"Unknown Cleaner application {app}")
    root = Path(os.environ.get("R2KERNEL_CLEANER_KEY_DIR", f"/tmp/r2kernel-cleaner-{os.getuid()}"))
    if not root.is_absolute():
        raise ValueError("R2KERNEL_CLEANER_KEY_DIR must be absolute")
    if provision:
        root.mkdir(mode=0o700, exist_ok=True)
    info = root.lstat()
    if not stat.S_ISDIR(info.st_mode) or info.st_uid != os.getuid() or info.st_mode & 0o077:
        raise PermissionError(f"Expected a private, owner-only key directory at {root}")
    path = root / (app + ".key")
    if provision and not path.exists():
        # Publish a complete key atomically. Never rotate a running App's key.
        with tempfile.NamedTemporaryFile(dir=root) as temporary:
            temporary.write(secrets.token_bytes(32))
            temporary.flush()
            try:
                os.link(temporary.name, path)
            except FileExistsError:
                pass
    with os.fdopen(os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK), "rb") as stream:
        info = os.fstat(stream.fileno())
        if not stat.S_ISREG(info.st_mode) or info.st_uid != os.getuid() or info.st_mode & 0o077:
            raise PermissionError(f"Expected a private key file at {path}")
        key = stream.read(33)
        if len(key) != 32:
            raise ValueError(f"Invalid Cleaner key length at {path}")
        return key


def simulation_grants(catalog: dict) -> dict[str, Grant]:
    return {
        app: Grant(app, app_key(app, provision=True), frozenset(actions),
                   frozenset(resource for name in actions for resource in catalog[name]["resources"]))
        for app, actions in _APPS.items()
    }
