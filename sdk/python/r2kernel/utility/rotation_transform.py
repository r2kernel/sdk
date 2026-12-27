"""Rotation and homogeneous-transform helpers (radians, meters).

SciPy is an optional dependency of the SDK; install it with the ``rotation`` extra
(``pip install 'r2kernel-client[rotation]'``) to use this module.
"""

from __future__ import annotations

from typing import TYPE_CHECKING

import numpy as np

if TYPE_CHECKING:
    from scipy.spatial.transform import Rotation as R


def _rotation_class():
    try:
        from scipy.spatial.transform import Rotation
    except ImportError as exc:
        raise ImportError(
            "r2kernel.utility.rotation_transform requires SciPy; "
            "install it with: pip install 'r2kernel-client[rotation]'"
        ) from exc
    return Rotation


###############################################################################
# 1) RPY <-> Rotation object
###############################################################################


def rpy_to_rotation(roll: float, pitch: float, yaw: float) -> R:
    """Rotation from roll (x), pitch (y) and yaw (z) in radians.

    The rotations are intrinsic in the order z, y, x: yaw first, then pitch
    about the new y axis, then roll about the new x axis.
    """
    return _rotation_class().from_euler('ZYX', [yaw, pitch, roll], degrees=False)


def rotation_to_rpy(rotation: R) -> tuple[float, float, float]:
    """(roll, pitch, yaw) in radians, the inverse of rpy_to_rotation."""
    y, p, r = rotation.as_euler('ZYX', degrees=False)
    return (r, p, y)

###############################################################################
# 2) ZYZ Euler <-> Rotation object
###############################################################################


def zyz_to_rotation(z1: float, y: float, z2: float) -> R:
    """Rotation from intrinsic ZYZ Euler angles in radians, in the order z1, y, z2."""
    # Lower case means fixed axes in SciPy, which is the same rotation in reverse order.
    return _rotation_class().from_euler('zyz', [z2, y, z1], degrees=False)


def rotation_to_zyz(rotation: R) -> np.ndarray:
    """ZYZ Euler angles [z1, y, z2] in radians, the inverse of zyz_to_rotation."""
    angles = rotation.as_euler('zyz', degrees=False)
    return angles[::-1]

###############################################################################
# 3) Quaternion <-> Rotation object
###############################################################################


def quaternion_to_rotation(quaternion: np.ndarray) -> R:
    """Rotation from a quaternion [x, y, z, w]. Reorder the elements when yours is [w, x, y, z]."""
    quaternion = np.asarray(quaternion, dtype=float)
    if quaternion.shape != (4,):
        raise ValueError("quaternion must be a 4-element array [x, y, z, w].")
    return _rotation_class().from_quat(quaternion)


def rotation_to_quaternion(rotation: R) -> np.ndarray:
    """Quaternion [x, y, z, w]."""
    return rotation.as_quat()

###############################################################################
# 4) Rotation Vector <-> Rotation object
###############################################################################


def rotvec_to_rotation(rx: float, ry: float, rz: float) -> R:
    """Rotation from a rotation vector (axis times angle), its x, y and z components in radians."""
    return _rotation_class().from_rotvec([rx, ry, rz])


def rotation_to_rotvec(rotation: R) -> np.ndarray:
    """Rotation vector [rx, ry, rz] (axis times angle) in radians."""
    return rotation.as_rotvec()


def convert_list_to_homogeneous(params, convention='rotvec'):
    """4x4 homogeneous transformation matrix from [tx, ty, tz, a1, a2, a3].

    The first three values are the translation in meters, the others the
    rotation in radians. convention tells how to read the rotation: 'rotvec'
    (rotation vector), 'rpy' (roll, pitch, yaw) or 'zyz' (ZYZ Euler angles).
    """
    if len(params) != 6:
        raise ValueError("params must have 6 elements [tx, ty, tz, a1, a2, a3].")

    tx, ty, tz, a1, a2, a3 = params

    if convention == 'rotvec':
        rot_obj = rotvec_to_rotation(a1, a2, a3)
    elif convention == 'rpy':
        rot_obj = rpy_to_rotation(a1, a2, a3)
    elif convention == 'zyz':
        rot_obj = zyz_to_rotation(a1, a2, a3)
    else:
        raise ValueError("convention must be 'rotvec', 'rpy' or 'zyz'.")

    T = np.eye(4)
    T[:3, :3] = rot_obj.as_matrix()
    T[:3, 3] = np.array([tx, ty, tz])

    return T
