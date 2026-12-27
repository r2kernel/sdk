"""Stop of a cleaner App against the real Platform Executor, client and Cleaner provider.

Only the components behind the Executor and the transport are simulated, so that a test can lose
one reply or restart the Executor at a chosen moment.
"""
from __future__ import annotations

import os
import sys
import tempfile
import threading
import time
import unittest
from collections import Counter
from pathlib import Path
from unittest.mock import Mock, patch


TUTORIALS = Path(__file__).resolve().parents[1]
EXECUTOR = TUTORIALS / "subsystems" / "component.cleaner_executor"
for path in (TUTORIALS.parent / "sdk" / "python", TUTORIALS / "lib", EXECUTOR,
             TUTORIALS / "subsystems" / "app.cleaner.radar"):
    if str(path) not in sys.path:
        sys.path.insert(0, str(path))

from cleaner_contract import PLATFORM_ID, app_key, load_settings, simulation_grants  # noqa: E402
from cleaner_executor import CleanerExecutorSubsystem  # noqa: E402
from providers import CleanerProvider  # noqa: E402
from r2kernel.interface import PreparedMessageCodec, PreparedSchemaContext  # noqa: E402
from r2kernel.manifest import load_deployment_manifest  # noqa: E402
from r2kernel.platform import PlatformClient, PlatformExecutor  # noqa: E402
from r2kernel.spec_paths import spec_root_candidates  # noqa: E402
from radar_app import RadarCleanerApp  # noqa: E402
from standard_types import pose, twist  # noqa: E402

RADAR, TELEOP = "app.cleaner.radar", "app.cleaner.teleop"


class Robot:
    """The components behind the Executor. A navigation goal drives until somebody ends it."""

    name = "component.cleaner_executor"
    now_ns = staticmethod(time.time_ns)

    def __init__(self) -> None:
        self.goal = ""
        self.driving = False
        self.calls: Counter = Counter()
        self.lose_start_reply = False
        self.drive_answers = True
        self.arm_ends = True
        self.lost_status = self.lost_cancels = 0
        self.closed = False
        self.gripper_obeys = True
        self.silent = False  # The navigation does not answer. Every call takes its whole timeout.
        self.canceled: list[str] = []

    @property
    def moving(self) -> bool:
        return bool(self.goal) or self.driving

    def start_bound_operation(self, *, binding, operation, **_):
        self.calls[operation] += 1
        if operation == "navigate_to_pose":
            self.goal = f"goal-{self.calls[operation]}"
            if self.lose_start_reply:
                raise TimeoutError("the start reply was lost")
        return {"target": binding, "operation_id": self.goal or operation}

    def _wait_in_vain(self, timeout_ms):
        time.sleep(timeout_ms / 1000)
        raise TimeoutError("no answer")

    def query_operation(self, *, target, operation_id, timeout_ms):
        if self.silent and target == "navigation":
            self._wait_in_vain(timeout_ms)
        if self.lost_status:
            self.lost_status -= 1
            time.sleep(0.3)
            return {"ok": False, "error_message": "timeout"}
        if target == "manipulation" and not self.arm_ends:
            return {"ok": True, "operation_id": operation_id, "state": "running"}
        if target == "navigation":
            return {"ok": True, "operation_id": operation_id,
                    "state": "running" if self.goal == operation_id else "canceled"}
        return {"ok": True, "operation_id": operation_id, "state": "succeeded", "result": {"completed": True}}

    def cancel_operation(self, *, target, operation_id, timeout_ms):
        self.canceled.append(target)
        if self.silent and target == "navigation":
            self._wait_in_vain(timeout_ms)
        if self.lost_cancels:
            self.lost_cancels -= 1
            raise TimeoutError("the cancel was lost")
        if self.goal == operation_id:
            self.goal = ""

    def transact_bound_control(self, **_):
        self.driving = True
        return {"ok": True, "result": {"accepted": True}}

    def call_bound_procedure(self, *, binding, procedure, timeout_ms, **_):
        self.calls[procedure] += 1
        if self.silent and binding == "navigation":
            self._wait_in_vain(timeout_ms)
        if binding == "navigation":
            self.goal = ""
            return {"ok": True, "result": {"value": True}}
        if procedure == "stop":
            if not self.drive_answers:
                raise TimeoutError("the drive does not answer")
            self.driving = False
            return {"ok": True, "result": {"accepted": True}}
        if procedure in {"open", "close"}:
            if not self.gripper_obeys:
                raise TimeoutError("the gateway has restarted")
            self.closed = procedure == "close"
            return {"ok": True, "result": {"success": True}}
        if procedure == "get_gripper_state":
            return {"ok": True, "result": {"value": not self.closed}}
        if procedure == "get_status":
            return {"ok": True, "result": {
                "drive_enabled": True, "fault_active": False, "mode": {"value": "active"}, "command_age_ms": 0,
                "applied_twist": twist(linear_x=float(self.driving))}}
        return {"ok": True, "result": {"value": True}}  # The incinerator's trigger.


class Transport:
    """Carry real requests and replies from the App to the Executor, and lose the chosen replies."""

    now_ns = staticmethod(time.time_ns)
    handlers: dict = {}

    def __init__(self, codec: PreparedMessageCodec) -> None:
        self._prepared_platform_codec = lambda: codec
        self.lose: Counter = Counter()

    def register_typed_procedure(self, name, handler, *, request_type, response_type):
        self.handlers = {**self.handlers, name: handler}

    def call_bound_procedure(self, *, binding, procedure, request_type, response_type, params, timeout_ms):
        request, reply = map(self._prepared_platform_codec().prepare_message, (request_type, response_type))
        result = reply.decode(reply.encode(self.handlers[procedure](request.decode(request.encode(params)))))
        if self.lose[procedure]:
            self.lose[procedure] -= 1
            return {"ok": False, "error_message": "the reply was lost"}
        return {"ok": True, "result": result}


class AppPlatformStopTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        environment = patch.dict(os.environ, R2KERNEL_CONTRACT_SPEC_ROOTS=str(EXECUTOR / "spec"))
        environment.start()
        cls.addClassCleanup(environment.stop)
        cls.codec = PreparedMessageCodec(PreparedSchemaContext(spec_root_candidates()))

    def setUp(self) -> None:
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.folder = Path(folder.name)
        environment = patch.dict(os.environ, R2KERNEL_CLEANER_KEY_DIR=str(self.folder / "keys"))
        environment.start()
        self.addCleanup(environment.stop)
        self.robot = Robot()
        self.transport = Transport(self.codec)
        self.clock_offset_ns = 0
        self.start_executor()
        self.addCleanup(self.stop_executor)
        self.app = self.make_app(RADAR)

    @staticmethod
    def manifest(app_id: str, subsystem: str):
        name = app_id.rsplit(".", 1)[-1]
        return load_deployment_manifest(TUTORIALS / "deployments" / f"{name}.deployment.yaml").subsystems[subsystem]

    def start_executor(self) -> None:
        manifest = self.manifest(RADAR, "component.cleaner_executor")
        self.executor = PlatformExecutor(
            manifest.path.parent / "catalog.yaml", {"cleaner": CleanerProvider(self.robot)},
            self.folder / "platform.sqlite", platform_id=PLATFORM_ID, grants=simulation_grants(manifest.platform_catalog),
            clock=lambda: time.time_ns() + self.clock_offset_ns, approve=lambda *_: True, codec=self.codec,
        )
        # A busy disk must not outlast the 1 s drive lease of the test.
        self.executor._ledger.db.execute("PRAGMA synchronous=OFF")
        self.transport.subsystem_manifest = manifest
        self.executor.register(self.transport)
        self.ended = threading.Event()
        self.ticks = threading.Thread(target=self.run_executor, args=(self.executor, self.ended))
        self.ticks.start()

    @staticmethod
    def run_executor(executor, ended) -> None:
        while not ended.wait(0.005):
            executor.tick()

    def stop_executor(self, *, crash: bool = False) -> None:
        self.ended.set()
        self.ticks.join()
        if crash:  # No device gets a closing stop.
            self.executor._ledger.db.close()
            self.executor._closed = True
        self.executor.close()

    def make_app(self, app_id: str) -> RadarCleanerApp:
        app = RadarCleanerApp.__new__(RadarCleanerApp)
        app._name, app._mode, app._observer = app_id, "radar", None
        app._status_lock = threading.RLock()
        app._active, app._last_action, app._last_result = True, "", {}
        app._platform_lock = threading.RLock()
        app._settings = {**load_settings(), "stop_timeout_s": 1.0}
        app._lease, app._open_tasks, app._stopped_at = None, set(), 0.0
        app._stop_loop, app._worker, app._targets = threading.Event(), None, Mock()
        app._logger, app.now_ns = Mock(), time.time_ns
        app._publish_status = Mock()
        self.transport.subsystem_manifest = self.manifest(app_id, app_id)
        app._client = PlatformClient.from_subsystem(
            self.transport, "platform", platform_id=PLATFORM_ID, key_id=app_id, secret=app_key(app_id))
        return app

    def navigate(self) -> threading.Thread:
        def run() -> None:
            try:
                self.app._navigate_to_pose(frame_id="map", target_pose=pose(x=0.9, y=0.9, yaw=0.0), timeout_s=30.0)
            except Exception as exc:
                self.error = exc

        self.error = None
        worker = threading.Thread(target=run)
        worker.start()
        self.addCleanup(worker.join, 5.0)
        self.wait_for(lambda: self.robot.goal)
        return worker

    def wait_for(self, condition, timeout_s: float = 10.0) -> None:
        deadline = time.monotonic() + timeout_s
        while not condition():
            self.assertLess(time.monotonic(), deadline, "timed out")
            time.sleep(0.002)

    def test_stop_ends_a_navigation_after_lost_replies(self) -> None:
        # The old App forgot the navigation at the first lost reply, and Stop left the robot driving.
        for lost in ({"get_task": 1}, {"submit_task": 1}, {"get_task": 1000}):
            with self.subTest(lost=lost):
                self.transport.lose.update(lost)
                worker = self.navigate()
                if lost.get("get_task") == 1000:
                    worker.join(5.0)
                    self.assertIsNotNone(self.error)
                    self.assertTrue(self.robot.moving)
                    self.transport.lose.clear()
                status = self.app._stop({})
                self.assertFalse(self.robot.moving)
                self.assertEqual((status["active"], status["last_action"]), (False, "radar.stop"))
                worker.join(5.0)
                self.assertFalse(worker.is_alive())
                self.app._stop_loop.clear()

    def test_stop_reports_a_navigation_that_has_not_ended(self) -> None:
        self.navigate()
        self.robot.drive_answers = False
        status = self.app._stop({})
        self.assertEqual((status["active"], status["last_action"]), (True, "drive.stop_failed"))
        self.robot.drive_answers = True
        self.assertFalse(self.app._stop({})["active"])

    def component(self) -> CleanerExecutorSubsystem:
        """The Component of the tutorial with its own worker, instead of the ticks of this test."""
        self.ended.set()
        self.ticks.join()
        node = CleanerExecutorSubsystem.__new__(CleanerExecutorSubsystem)
        node._executor, node._settings, node._logger, node._name = self.executor, load_settings(), Mock(), "executor"
        node._stop_worker, node._stopping, node._stopped = (threading.Event() for _ in range(3))
        node._worker = None
        for method in ("start_event_transport", "start_procedure_server", "stop_procedure_server", "stop_event_transport"):
            setattr(node, method, Mock())
        node.on_start()
        self.addCleanup(node._end_worker)
        return node

    def test_the_component_stops_the_robot_whatever_is_known(self) -> None:
        # One lost reply made the outcome unknown, and then no stop reached the robot at all.
        node = self.component()
        for stop, lost in ((node.on_stop, "lost_status"), (node.on_pause, "lost_cancels"), (node.on_terminate, "lost_status")):
            with self.subTest(stop=stop.__name__, lost=lost):
                if node._worker is None:
                    node.on_start()
                self.navigate()
                setattr(self.robot, lost, 1)
                if lost == "lost_status":
                    self.wait_for(lambda: not self.robot.lost_status)
                self.assertTrue(stop())
                self.assertFalse(self.robot.moving)
                self.app._open_tasks.clear()

    def test_the_component_reports_a_stop_that_no_device_confirms(self) -> None:
        node = self.component()
        self.navigate()
        self.robot.lost_cancels = 1_000_000
        began = time.monotonic()
        with self.assertRaisesRegex(RuntimeError, "not confirmed"):
            node.on_stop()
        self.assertLess(time.monotonic() - began, 2.5)
        self.assertTrue(self.robot.moving)
        self.robot.lost_cancels = 0  # The ticks go on and repeat the stop.
        self.wait_for(lambda: not self.robot.moving)
        self.assertTrue(node.on_stop())
        self.assertIsNone(node._worker)

    def test_terminate_ends_in_time_when_a_device_is_silent(self) -> None:
        # Control kills the program after 3 s. Until then every other device must have its stop.
        node = self.component()
        self.navigate()
        self.robot.arm_ends = False
        self.app._settings["task_timeout_s"] = 0.1
        with self.assertRaises(TimeoutError):
            self.app._extend_arm(1.0)
        self.robot.silent = True
        time.sleep(0.05)  # The worker waits for the navigation now.
        began = time.monotonic()
        with self.assertRaisesRegex(RuntimeError, "not confirmed"):
            node.on_terminate()
        self.assertLess(time.monotonic() - began, 2.5)
        self.assertEqual(set(self.robot.canceled), {"navigation", "manipulation"})
        node.stop_event_transport.assert_called_once_with()

    def test_stop_cancels_every_task_before_it_waits(self) -> None:
        class OrderedKeys(dict):  # A set has no order. The old Stop failed when it met the arm first.
            def add(self, key):
                self[key] = None

            def discard(self, key):
                self.pop(key, None)

        self.app._open_tasks = OrderedKeys()
        self.robot.arm_ends = False
        self.app._settings["task_timeout_s"] = 0.1
        with self.assertRaises(TimeoutError):
            self.app._extend_arm(1.0)
        self.navigate()
        status = self.app._stop({})
        self.assertFalse(self.robot.moving)
        # The arm has not ended, and the App says so.
        self.assertEqual((status["last_action"], len(self.app._open_tasks)), ("drive.stop_failed", 1))

    def test_a_gripper_command_without_effect_ends(self) -> None:
        # After a restart of the gateway the first command fails, and the gripper stands still.
        self.robot.gripper_obeys = False
        with patch("providers.GRIPPER_COMMAND_S", 0.3), self.assertRaises(RuntimeError):
            self.app._close_gripper()
        self.wait_for(lambda: self.app._client.list_tasks()[-1]["state"] == "failed")
        self.robot.gripper_obeys = True
        self.assertTrue(self.app._close_gripper()["closed"])

    def test_a_lost_start_reply_stops_the_robot_and_frees_the_drive(self) -> None:
        # Without the operation ID the old provider could neither ask nor cancel. The robot drove
        # to the goal, and the drive stayed reserved until an operator released it.
        self.robot.lose_start_reply = True
        self.navigate()
        self.wait_for(lambda: not self.robot.moving)
        self.robot.lose_start_reply = False
        self.wait_for(lambda: self.app._client.list_tasks()[-1]["state"] == "failed")
        self.assertEqual(self.app._client.list_tasks()[-1]["error"], "navigation_unconfirmed")
        self.navigate()
        self.assertEqual(self.robot.calls["navigate_to_pose"], 2)
        self.app._stop({})

    def test_a_restarted_executor_ends_the_navigation_of_the_one_before(self) -> None:
        self.navigate()
        self.stop_executor(crash=True)
        self.assertTrue(self.robot.moving)
        self.robot.drive_answers = False
        self.start_executor()
        self.wait_for(lambda: self.robot.calls["cancel_navigation"] > 2)
        self.app._client.describe_catalog()
        self.assertEqual(self.app._client.list_tasks()[-1]["error"], "navigation_stop_unconfirmed")
        self.robot.drive_answers = True
        self.wait_for(lambda: self.app._client.list_tasks()[-1]["state"] == "failed")
        self.assertFalse(self.robot.moving)
        self.assertEqual(self.robot.calls["navigate_to_pose"], 1)

    def test_work_that_never_started_is_a_normal_failed_task(self) -> None:
        self.app._settings["stop_timeout_s"] = 10.0  # On a busy computer the restart can take more than 1 s.
        for error in ("expired", "interrupted"):
            with self.subTest(error=error):
                self.ended.set()
                self.ticks.join()
                caught = []

                def close_gripper() -> None:
                    try:
                        self.app._close_gripper()
                    except RuntimeError as exc:
                        caught.append(str(exc))

                worker = threading.Thread(target=close_gripper)
                worker.start()
                self.addCleanup(worker.join, 5.0)
                self.wait_for(self.executor._ledger.active)
                if error == "expired":
                    with self.executor._guard:
                        self.clock_offset_ns = 10_000_000_000
                        self.executor.tick()
                        self.clock_offset_ns = 0
                self.stop_executor(crash=True)
                self.start_executor()
                worker.join(5.0)
                self.assertRegex(caught[0], f"failed: {error}")
                self.assertEqual(self.app._open_tasks, set())
        self.assertEqual(self.robot.calls["close"], 0)

    def test_drive_and_stop_work_again_after_an_executor_restart(self) -> None:
        self.app = self.make_app(TELEOP)
        for refreshed in (True, False):
            with self.subTest(first_refresh_arrives=refreshed):
                self.assertTrue(self.app._drive(vx=0.3)["accepted"])
                self.stop_executor()
                self.start_executor()
                if not refreshed:
                    self.transport.lose["describe_catalog"] = 1
                self.assertTrue(self.app._stop_drive()["accepted"])
                self.assertFalse(self.robot.moving)
                self.assertIsNone(self.app._lease)
                self.assertTrue(self.app._drive(vx=0.1)["accepted"])
                self.app._stop_drive()

    def test_a_lost_catalogue_reply_does_not_disable_the_next_command(self) -> None:
        self.app = self.make_app(TELEOP)
        # The client must keep the catalogue it knows until a complete new one has arrived.
        self.app._drive(vx=0.3)
        self.stop_executor()
        self.start_executor()
        self.transport.lose["describe_catalog"] = 1
        with self.assertRaisesRegex(Exception, "generation_changed"):
            self.app._drive(vx=0.3)
        self.wait_for(lambda: not self.robot.moving)
        self.assertTrue(self.app._drive(vx=0.3)["accepted"])
        self.assertEqual(self.app._client.list_tasks(), [])
        self.app._stop_drive()

    def test_stop_ends_a_collection_without_another_step_or_report(self) -> None:
        # The arm needs a moment. Stop arrives meanwhile, and nothing may follow it.
        reached, go_on = threading.Event(), threading.Event()
        real_extend = self.app._extend_arm

        def slow_arm(value):
            result = real_extend(value)
            reached.set()
            go_on.wait(5.0)
            return result

        self.app._extend_arm = slow_arm
        worker = threading.Thread(target=self.app._collect_target, args=({"id": "trash"},), kwargs={"body_distance": 0.1})
        self.app._worker = worker
        worker.start()
        self.assertTrue(reached.wait(5.0))
        self.assertFalse(self.app._stop({})["active"])
        before = Counter(self.robot.calls)
        self.app._start({})
        self.assertIs(self.app._worker, worker)  # A second worker may not run beside the first one.
        go_on.set()
        worker.join(5.0)
        self.assertFalse(worker.is_alive())
        self.assertEqual(self.robot.calls, before)
        self.assertEqual((self.app._active, self.app._last_action), (False, "radar.stop"))

    def test_reset_ends_the_run_of_a_degraded_app(self) -> None:
        self.app._loop_period = 0.005
        self.app._loop_once = Mock()
        self.app.stop_procedure_server = Mock()
        self.app._start({})
        self.wait_for(lambda: self.app._loop_once.called)
        self.assertTrue(self.app.on_reset())
        self.assertFalse(self.app._worker.is_alive())
        self.assertFalse(self.app._active)

    def test_a_drive_that_waited_for_the_stop_does_not_undo_it(self) -> None:
        self.app = self.make_app(TELEOP)
        self.app._drive(vx=0.3)
        result = {}
        with self.app._platform_lock:
            late = threading.Thread(target=lambda: result.update(self.app._drive(vx=0.3)))
            late.start()
            time.sleep(0.05)
            self.app._stop_drive()
        late.join(5.0)
        self.assertEqual((result["accepted"], result["reason"]), (False, "stopped"))
        self.assertFalse(self.robot.moving)

    def test_a_command_that_is_not_a_finite_number_moves_nothing(self) -> None:
        for value in (float("nan"), float("inf")):
            with self.subTest(value=value):
                with self.assertRaisesRegex(ValueError, "finite"):
                    self.app._drive(vx=value)
                with self.assertRaisesRegex(ValueError, "finite"):
                    self.app._move_arm(value)
        self.assertFalse(self.robot.moving)
        self.assertEqual(self.robot.calls["move_j"], 0)


if __name__ == "__main__":
    unittest.main()
