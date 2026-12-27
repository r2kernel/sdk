"""Exercise the three packaged Cleaner Apps with a private Control and 2D simulator."""
from __future__ import annotations

import argparse
import base64
from contextlib import ExitStack
import inspect
import multiprocessing
import os
from pathlib import Path
import sys
import tempfile
import threading
import time
from unittest.mock import patch

from r2kernel.datatype.common import DeviceState
from r2kernel.manifest import load_deployment_manifest

from run_control import bind, manager


ROOT = Path(__file__).resolve().parents[2]
for folder in [ROOT / "simulator", ROOT / "lib", *(ROOT / "subsystems").glob("*/")]:
    sys.path.insert(0, str(folder))

from arena_server import ArenaServer  # noqa: E402
from burn_sound import make_burn_sound  # noqa: E402
from cleaner_executor import CleanerExecutorSubsystem  # noqa: E402
from compound import CleanerCompoundSubsystem  # noqa: E402
from device_gateway import DeviceGatewaySubsystem  # noqa: E402
from gripper_controller import GripperControllerSubsystem  # noqa: E402
from incinerator_controller import IncineratorControllerSubsystem  # noqa: E402
from learned_radar_app import LearnedRadarCleanerApp  # noqa: E402
from localizer import LocalizerSubsystem  # noqa: E402
from manipulation_controller import ManipulationControllerSubsystem  # noqa: E402
from mobile_controller import MobileControllerSubsystem  # noqa: E402
from navigation import NavigationSubsystem  # noqa: E402
from perception_controller import PerceptionControllerSubsystem  # noqa: E402
from radar_app import RadarCleanerApp  # noqa: E402
from standard_types import pose  # noqa: E402
from teleop_app import TeleopCleanerApp  # noqa: E402


APPS = {"teleop": TeleopCleanerApp, "radar": RadarCleanerApp, "learned-radar": LearnedRadarCleanerApp}
# Initialize Event publishers before the corresponding subscribers.
STAGES = [
    [DeviceGatewaySubsystem, MobileControllerSubsystem, ManipulationControllerSubsystem,
     GripperControllerSubsystem, IncineratorControllerSubsystem, PerceptionControllerSubsystem],
    [LocalizerSubsystem],
    [NavigationSubsystem, CleanerExecutorSubsystem, CleanerCompoundSubsystem],
]


def check_burn_sound(sound, listener):
    """Fetch the sound as the browser does. Nothing of it may be missing or changed."""
    expected, heard = make_burn_sound(), b""
    deadline = time.monotonic() + 5
    while len(heard) < len(expected):
        if time.monotonic() >= deadline:
            raise RuntimeError(f"Heard only {len(heard)} of {len(expected)} bytes of the burn sound")
        time.sleep(0.1)
        listener = sound.read(listener["session_id"], listener["first_frame_index"] + listener["frame_count"])
        heard += base64.b64decode(listener["payload"])
    print("burn sound", len(heard), "bytes", flush=True)
    if heard[:len(expected)] != expected:
        raise RuntimeError("The burn sound has a gap or other audio")


def check_burn_after_a_failure(app, arena):
    """A burner that answers too late fails one burn. It must not block the next one."""
    incinerate = arena.incinerate

    def answer_late(params=None):
        arena.incinerate = incinerate
        time.sleep(0.3)
        return incinerate(params)

    arena.incinerate = answer_late
    late = app._command({"action": "burn"})["result"]
    after = app._command({"action": "burn"})["result"]
    print("late burn", late.get("error"), "- next burn", after, flush=True)
    if "pulse_incomplete" not in str(late.get("error")) or after.get("fired") is not True:
        raise RuntimeError("A failed burn blocks the incinerator")


def exercise(app, arena, sound):
    if app.binding_target("platform") != "component.cleaner_executor":
        raise RuntimeError("Unexpected platform binding")
    print(app.name, sorted(app.platform.describe_catalog()), flush=True)
    if isinstance(app, TeleopCleanerApp):
        # An empty pulse must complete without reserving the incinerator forever.
        listener = sound.read()
        empty = app._command({"action": "burn"})["result"]
        print("empty burn", empty, flush=True)
        if empty.get("fired") is not True or arena.get_state()["score"]["burned"] != 0:
            raise RuntimeError(f"Unexpected empty disposal result: {empty}")
        check_burn_sound(sound, listener)
        check_burn_after_a_failure(app, arena)
        steps = {"forward": "accepted", "stop": "accepted", "open": "opened", "extend": "completed",
                 "close": "closed", "shrink": "completed", "burn": "fired"}
        for action, field in steps.items():
            result = app._command({"action": action})["result"]
            print(action, result, flush=True)
            if result.get(field) is not True:
                raise RuntimeError(f"Unexpected {action} result: {result}")
            if action == "extend":
                robot = arena.get_state()["robot"]
                arena.spawn_trash({"x": robot["reach_x"], "y": robot["reach_y"]})
            if action == "close" and not arena.get_state()["robot"]["holding"]:
                raise RuntimeError("The simulated gripper did not pick up the sample")
        score = arena.get_state()["score"]
        if score["burned"] != 1 or score["payload"] != 0:
            raise RuntimeError("The simulator did not confirm one disposal")
        app._drive(vx=0.2)
        lease = app._lease
        time.sleep(app._settings["drive_lease_ms"] / 1000)
        state = app.platform.get_session(lease["session_id"])["state"]
        print("drive lease", state, flush=True)
        if state != "expired" or arena.get_state()["robot"]["target_vx"] != 0:
            raise RuntimeError("An unattended drive reference survived its lease")
    else:
        time.sleep(1)
        scan = app._scan()
        print("scan", scan["source_frame_id"], len(scan["detections"]), flush=True)
        if isinstance(app, LearnedRadarCleanerApp):
            print("pose", app._fresh_pose(), flush=True)
            # The first loop adopts the radar session and surveys one sweep.
            deadline = time.monotonic() + app._settings["learned_survey_s"] + 10
            app._loop_once()
            while app._last_action == "learned_radar.survey":
                if time.monotonic() >= deadline:
                    raise RuntimeError("The policy never left its initial survey")
                time.sleep(app._loop_period)
                app._loop_once()
            print("policy", app._last_action, flush=True)
            app._stop_drive()
        else:
            before = arena.get_state()["robot"]["x"]
            goal = app._navigate_to_pose(frame_id="cleaner_base", target_pose=pose(x=0.05))
            print("navigation", goal, flush=True)
            if not goal.get("completed") or arena.get_state()["robot"]["x"] <= before:
                raise RuntimeError("Navigation failed")


def node_for(cls, root, deployment, url):
    package = Path(inspect.getfile(cls)).parent
    os.environ["R2KERNEL_CONTRACT_SPEC_ROOTS"] = str(package / "spec") if (package / "spec").is_dir() else ""
    options = {"simulator_url": url} if cls is DeviceGatewaySubsystem else {"deployment_manifest_path": deployment}
    return cls(user_data_path=str(root / cls.__name__), log_level="WARNING", **options)


def component_process(pipe, *args):
    node = node_for(*args)
    try:
        node.initialize()
        pipe.send(node.state)
        if pipe.recv() == "start":
            node.start()
            pipe.send(node.state)
            pipe.recv()
    finally:
        node.terminate()


def stop_node(process, pipe):
    try:
        if process.is_alive():
            pipe.send("stop")
    except BrokenPipeError:
        pass
    finally:
        pipe.close()
        process.join(5)
        if process.is_alive():
            process.terminate()
            process.join()


def check_state(pipe, state, name):
    if not pipe.poll(60) or pipe.recv() != state:
        raise RuntimeError(f"{name} did not reach {state}")


def run(binary, name):
    deployment = load_deployment_manifest(ROOT / "deployments" / f"{name}.deployment.yaml")
    with tempfile.TemporaryDirectory() as tmp, ExitStack() as cleanup:
        root = Path(tmp)
        cleanup.enter_context(manager(binary, root))
        cleanup.enter_context(patch.dict(os.environ, R2KERNEL_CLEANER_KEY_DIR=str(root / "keys"),
                                         R2KERNEL_CONTRACT_SPEC_ROOTS=""))
        server = cleanup.enter_context(ArenaServer(("127.0.0.1", 0), quiet=True))
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        cleanup.callback(thread.join)
        cleanup.callback(server.shutdown)
        # Each Component has its own interpreter and package-local schema roots.
        ctx = multiprocessing.get_context("spawn")
        url = f"http://127.0.0.1:{server.server_port}"
        nodes = []
        for stage in STAGES:
            for cls in stage:
                parent, child = ctx.Pipe()
                process = ctx.Process(target=component_process, args=(child, cls, root, str(deployment.path), url))
                process.start()
                cleanup.callback(stop_node, process, parent)
                child.close()
                nodes.append((parent, cls.__name__))
            for pipe, label in nodes[-len(stage):]:
                check_state(pipe, DeviceState.READY, label)
        app = node_for(APPS[name], root, str(deployment.path), url)
        cleanup.callback(app.terminate)
        app.initialize()
        if app.state != DeviceState.READY:
            raise RuntimeError(f"{app.name} did not initialize: {app.state}")
        bind(deployment)
        for pipe, label in nodes:
            pipe.send("start")
            check_state(pipe, DeviceState.OPERATING, label)
        app.start()
        if app.state != DeviceState.OPERATING:
            raise RuntimeError(f"{app.name} did not start: {app.state}")
        exercise(app, server.arena, server.sound)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, required=True)
    parser.add_argument("--app", choices=[*APPS, "all"], default="all")
    args = parser.parse_args()
    for name in (APPS if args.app == "all" else [args.app]):
        run(args.binary, name)
