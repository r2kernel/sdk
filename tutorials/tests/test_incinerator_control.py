from __future__ import annotations

import http.client
import sys
import threading
import time
import unittest
import urllib.error
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import Mock, patch


ROOT = next(parent for parent in Path(__file__).resolve().parents if (parent / "subsystems").is_dir())
INCINERATOR_DIR = ROOT / "subsystems" / "component.incinerator"
GATEWAY_DIR = ROOT / "subsystems" / "gateway.device_gateway"
for path in (INCINERATOR_DIR, GATEWAY_DIR, ROOT / "lib", ROOT / "simulator"):
    if str(path) not in sys.path:
        sys.path.insert(0, str(path))

from arena import ArenaSimulator  # noqa: E402
from device_gateway import DeviceGatewaySubsystem, SimulatorClient  # noqa: E402
from incinerator_controller import IncineratorControllerSubsystem  # noqa: E402
from control_cycles import ControlCycleIssuer, ControlCycleOrdering  # noqa: E402

SOURCE = "component.incinerator"


def drive_result(applied: bool = True, detail: str = "") -> tuple[bool, dict[str, object]]:
    status = "applied" if applied else "rejected"
    result: dict[str, object] = {"status": status}
    if detail:
        result["detail"] = detail
    return applied, {"ok": True, "result": result}


def cycle(sequence: int, intent: str = "command", state_revision: int | None = None, generation: int = 10) -> dict:
    return {
        "generation": generation,
        "sequence": sequence,
        "intent": intent,
        "state_revision": sequence if state_revision is None else state_revision,
    }


def context(valid_until_sync_ns: int = 5_000, source: str = SOURCE) -> SimpleNamespace:
    return SimpleNamespace(source_subsystem=source, valid_until_sync_ns=valid_until_sync_ns)


def output_gateway(now_ns: int = 1_000) -> DeviceGatewaySubsystem:
    gateway = DeviceGatewaySubsystem.__new__(DeviceGatewaySubsystem)
    gateway._name = "gateway.device_gateway"
    gateway._digital_outputs = {}
    gateway._digital_output_expiry_ns = {}
    gateway._digital_output_lock = threading.Lock()
    gateway._digital_outputs_open = True
    gateway._digital_output_ordering = ControlCycleOrdering()
    gateway._digital_output_hold = None
    gateway._digital_watchdog_stop = threading.Event()
    gateway._digital_watchdog_thread = None
    gateway._simulator = Mock()
    gateway._simulator.call.return_value = {"ok": True}
    gateway.now_ns = Mock(return_value=now_ns)
    gateway._logger = Mock()
    return gateway


def trigger_component(pulse_ms: float = 5.0) -> IncineratorControllerSubsystem:
    component = IncineratorControllerSubsystem.__new__(IncineratorControllerSubsystem)
    component._burn_lock = threading.Lock()
    component._pulse_ms = pulse_ms
    component._control_period_ms = 5.0
    component._output_index = 1
    component._sound = Mock()
    component._logger = Mock()
    return component


class IncineratorControlTest(unittest.TestCase):
    def test_refresh_period_includes_control_round_trip(self):
        component = trigger_component(pulse_ms=12.0)
        now = 0.0
        ticks = []

        def advance(duration):
            nonlocal now
            now += duration

        def drive(value):
            ticks.append((value, round(now * 1000)))
            advance(0.002)
            return drive_result()

        component._drive_output = drive
        with patch("incinerator_controller.time", monotonic=lambda: now, sleep=advance):
            self.assertTrue(component._trigger({})["value"])
        self.assertEqual(ticks, [(True, 0), (True, 5), (True, 10), (False, 12)])

    def test_trigger_refreshes_output_and_confirms_safe_off(self) -> None:
        component = trigger_component(pulse_ms=12.0)
        component._drive_output = Mock(return_value=drive_result())
        result = component._trigger({})

        values = [call.args[0] for call in component._drive_output.call_args_list]
        self.assertGreaterEqual(values.count(True), 2)
        self.assertEqual(values[-1], False)
        self.assertTrue(result["value"])
        component._sound.play.assert_called_once_with()

    def test_rejected_trigger_still_deasserts_output(self) -> None:
        component = trigger_component()
        component._drive_output = Mock(side_effect=[drive_result(False), drive_result(True)])
        result = component._trigger({})

        self.assertEqual([call.args[0] for call in component._drive_output.call_args_list], [True, False])
        self.assertFalse(result["value"])
        component._sound.play.assert_not_called()

    def test_high_transport_timeout_is_reported_and_still_deasserts(self) -> None:
        component = trigger_component()
        component._drive_output = Mock(side_effect=[
            (False, {"ok": False, "transport": {"ok": False, "error": "timeout", "timeout": True},
                     "payload": {"private_marker": "must-not-be-logged"}}),
            drive_result(True),
        ])

        result = component._trigger({})

        self.assertFalse(result["value"])
        self.assertEqual([call.args[0] for call in component._drive_output.call_args_list], [True, False])
        component.logger.warning.assert_called_once_with("Trigger", "HIGH: timeout")
        self.assertFalse(component._burn_lock.locked())

    def test_high_domain_rejection_is_reported_and_still_deasserts(self) -> None:
        component = trigger_component()
        component._drive_output = Mock(side_effect=[
            drive_result(False, detail="keep must name the current output state_revision"),
            drive_result(True),
        ])

        result = component._trigger({})

        self.assertFalse(result["value"])
        self.assertEqual([call.args[0] for call in component._drive_output.call_args_list], [True, False])
        component.logger.warning.assert_called_once_with(
            "Trigger", "HIGH: digital output rejected: keep must name the current output state_revision")
        self.assertFalse(component._burn_lock.locked())

    @patch("incinerator_controller.SAFE_OFF_RETRY_S", 0.03)
    def test_an_output_that_is_never_confirmed_off_is_an_error_not_a_false_answer(self) -> None:
        component = trigger_component()
        component._drive_output = Mock(side_effect=lambda value: drive_result(value))

        with self.assertRaisesRegex(RuntimeError, "not confirmed off: safe-off: digital output rejected"):
            component._trigger({})

        self.assertGreaterEqual([call.args[0] for call in component._drive_output.call_args_list].count(False), 2)
        self.assertTrue(component._drive_output.call_args_list[0].args[0])
        self.assertFalse(component._drive_output.call_args_list[-1].args[0])
        component.logger.warning.assert_called_once_with("Trigger", "safe-off: digital output rejected")
        self.assertFalse(component._burn_lock.locked())

    def test_safe_off_is_repeated_until_the_gateway_confirms_it(self) -> None:
        component = trigger_component()
        component._drive_output = Mock(side_effect=[
            TimeoutError("late"), TimeoutError("late"), drive_result(False), drive_result(True)])

        self.assertEqual(component._trigger({}), {"value": False})

        self.assertEqual([call.args[0] for call in component._drive_output.call_args_list], [True, False, False, False])
        component.logger.warning.assert_called_once_with("Trigger", "TimeoutError: late")
        self.assertFalse(component._burn_lock.locked())

    def test_a_second_trigger_during_a_pulse_is_an_error(self) -> None:
        component = trigger_component()
        component._drive_output = Mock()
        with component._burn_lock, self.assertRaisesRegex(RuntimeError, "still running"):
            component._trigger({})
        component._drive_output.assert_not_called()

    @patch("incinerator_controller.SAFE_OFF_RETRY_S", 0.0)
    def test_failed_high_and_safe_off_both_remain_in_warning(self) -> None:
        component = trigger_component()
        component._drive_output = Mock(side_effect=[
            (False, {"ok": False, "transport": {"error": "timeout", "timeout": True}}),
            drive_result(False),
        ])

        with self.assertRaisesRegex(RuntimeError, "not confirmed off"):
            component._trigger({})

        self.assertEqual([call.args[0] for call in component._drive_output.call_args_list], [True, False])
        component.logger.warning.assert_called_once_with(
            "Trigger", "HIGH: timeout; safe-off: digital output rejected")
        self.assertFalse(component._burn_lock.locked())

    def test_drive_output_commands_changes_and_keeps_a_held_high_output(self) -> None:
        component = trigger_component()
        component._binding = "timed_digital_output"
        component._control_period_ms = 20.0
        component._last_control_tick_ns = None
        component._output_cycles = ControlCycleIssuer(lambda: 10)
        component._held_value = None
        component.now_ns = Mock(return_value=1_000)
        gateway = output_gateway()

        def transact(**kwargs):
            self.assertEqual(kwargs["topic"], "digital_output_control")
            self.assertEqual(kwargs["request_type"], "msg.io.digital.timed_output.v1/TimedOutputControlRequest")
            self.assertEqual(kwargs["response_type"], "msg.io.digital.timed_output.v1/TimedOutputControlResponse")
            return {"ok": True, "result": gateway._digital_output_control(kwargs["value"], context())}

        component.transact_bound_control = Mock(side_effect=transact)

        self.assertTrue(component._drive_output(True)[0])
        self.assertTrue(component._drive_output(True)[0])
        self.assertTrue(component._drive_output(False)[0])

        requests = [call.kwargs["value"] for call in component.transact_bound_control.call_args_list]
        self.assertEqual(requests[0], {"cycle": cycle(1), "output": {"index": 1, "value": True}})
        self.assertEqual(requests[1], {"cycle": cycle(2, "keep", state_revision=1)})
        self.assertEqual(requests[2], {"cycle": cycle(3, state_revision=2), "output": {"index": 1, "value": False}})
        # A reply may take as long as the gateway holds the output, but not longer.
        limits = [(call.kwargs["deadline_ms"], call.kwargs["timing"]["valid_for_ns"])
                  for call in component.transact_bound_control.call_args_list]
        self.assertEqual(limits, [(100.0, 100_000_000), (100.0, 100_000_000), (200.0, 200_000_000)])
        self.assertFalse(gateway._digital_outputs[1])

    def test_drive_output_recommands_after_a_rejected_keep(self) -> None:
        component = trigger_component()
        component._binding = "timed_digital_output"
        component._last_control_tick_ns = None
        component._output_cycles = ControlCycleIssuer(lambda: 10)
        component._held_value = True
        component._output_cycles.command()
        component.now_ns = Mock(return_value=1_000)

        def respond(**kwargs):
            sent = kwargs["value"]["cycle"]
            status = "rejected" if sent["intent"] == "keep" else "applied"
            return {"ok": True, "result": {"cycle": sent, "status": status, "channel_index": 1}}

        component.transact_bound_control = Mock(side_effect=respond)

        self.assertFalse(component._drive_output(True)[0])
        self.assertTrue(component._drive_output(True)[0])
        intents = [call.kwargs["value"]["cycle"]["intent"] for call in component.transact_bound_control.call_args_list]
        self.assertEqual(intents, ["keep", "command"])

    def test_gateway_incinerates_only_on_rising_edge(self) -> None:
        gateway = output_gateway()

        gateway._apply_digital_output(1, True)
        gateway._apply_digital_output(1, True)
        gateway._apply_digital_output(1, False)

        incinerate_calls = [call for call in gateway._simulator.call.call_args_list if call.args[0] == "incinerate"]
        self.assertEqual(len(incinerate_calls), 1)
        self.assertFalse(gateway._digital_outputs[1])

    def test_empty_pulse_then_loaded_pulse_with_real_arena(self) -> None:
        arena = ArenaSimulator(now_ns=lambda: 1_000)
        gateway = output_gateway()
        gateway._simulator.call.side_effect = lambda operation, params=None: getattr(arena, operation)(params)

        def pulse(sequence: int) -> None:
            for request in (
                {"cycle": cycle(sequence), "output": {"index": 1, "value": True}},
                {"cycle": cycle(sequence + 1, "keep", state_revision=sequence)},
                {"cycle": cycle(sequence + 2), "output": {"index": 1, "value": False}},
            ):
                response = gateway._digital_output_control(request, context())
                self.assertEqual(response["status"], "applied", response)
            self.assertFalse(gateway._digital_outputs[1])
            self.assertEqual(gateway._digital_output_expiry_ns, {})

        pulse(1)
        self.assertEqual(arena.get_state()["score"]["burned"], 0)
        robot = arena.set_arm({"extension": 1.0})["robot"]
        arena.spawn_trash({"x": robot["reach_x"], "y": robot["reach_y"]})
        arena.set_gripper({"open": False})
        arena.set_arm({"extension": 0.0})
        self.assertEqual(arena.get_state()["score"]["payload"], 1)
        pulse(4)
        score = arena.get_state()["score"]
        self.assertEqual((score["payload"], score["burned"]), (0, 1))

    def test_failed_or_incomplete_reply_is_not_an_empty_pulse(self) -> None:
        empty = ArenaSimulator(now_ns=lambda: 1_000).incinerate()
        for result in ({}, {"ok": "false"}, {"ok": False}, {"ok": False, "burned": []},
                       {**empty, "error": "unavailable"}, {**empty, "burned": ["trash-1"]},
                       {**empty, "state": {**empty["state"], "reason": "get_state"}},
                       {**empty, "state": {**empty["state"], "score": {"payload": 1}}}):
            with self.subTest(result=result):
                gateway = output_gateway()
                gateway._simulator.call.return_value = result
                response = gateway._digital_output_control(
                    {"cycle": cycle(1), "output": {"index": 1, "value": True}}, context())
                self.assertEqual(response["status"], "device_error")
                self.assertIsNone(gateway._digital_output_hold)

    def test_a_high_whose_reply_was_lost_is_switched_off_by_the_watchdog(self) -> None:
        # The driver may have switched on. The output still reads LOW, because nothing confirmed HIGH.
        for end in ("watchdog", "shutdown"):
            with self.subTest(end=end):
                gateway = output_gateway(now_ns=1_000)
                gateway._simulator.call.side_effect = RuntimeError("the reply was lost")
                response = gateway._digital_output_control(
                    {"cycle": cycle(1), "output": {"index": 1, "value": True}}, context(2_000))
                self.assertEqual(response["status"], "device_error")
                gateway._simulator.call.side_effect = None
                applied = gateway._apply_digital_output = Mock()
                if end == "watchdog":
                    gateway.now_ns.return_value = 3_000
                    gateway._start_digital_output_watchdog()
                    self.addCleanup(gateway._digital_watchdog_stop.set)
                    deadline = time.monotonic() + 3.0
                    while not applied.called and time.monotonic() < deadline:
                        time.sleep(0.005)
                    gateway._digital_watchdog_stop.set()
                else:
                    gateway._stop_digital_output_watchdog()
                applied.assert_called_once_with(1, False)
                self.assertEqual(gateway._digital_output_expiry_ns, {})

    def test_a_broken_simulator_connection_is_one_kind_of_error(self) -> None:
        for error in (ConnectionResetError("reset"), http.client.RemoteDisconnected("closed"),
                      http.client.IncompleteRead(b""), TimeoutError("late"), urllib.error.URLError("refused")):
            with self.subTest(error=type(error).__name__), patch("urllib.request.urlopen", side_effect=error):
                with self.assertRaisesRegex(RuntimeError, "simulator request failed"):
                    SimulatorClient("http://127.0.0.1:1").call("get_state")

    def test_termination_waits_for_the_running_pulse(self) -> None:
        # A LOW from the lifecycle thread made the next refresh of the pulse a second rising edge.
        component = trigger_component(pulse_ms=80.0)
        component.stop_procedure_server = Mock()
        outputs, running = [], threading.Event()

        def drive(value: bool):
            outputs.append(value)
            running.set()
            return True, {}

        component._drive_output = drive
        pulse = threading.Thread(target=component._trigger, args=({},))
        pulse.start()
        self.assertTrue(running.wait(3.0))
        component.on_terminate()
        pulse.join(3.0)
        self.assertFalse(any(outputs[outputs.index(False):]), outputs)

    def test_gateway_command_applies_output_and_arms_the_validity_lease(self) -> None:
        gateway = output_gateway()

        response = gateway._digital_output_control(
            {"cycle": cycle(1), "output": {"index": 1, "value": True}}, context(5_000))

        self.assertEqual(response, {"cycle": cycle(1), "status": "applied", "channel_index": 1})
        self.assertNotIn("observed_value", response)
        self.assertTrue(gateway._digital_outputs[1])
        self.assertEqual(gateway._digital_output_expiry_ns, {1: 5_000})

    def test_gateway_keep_renews_the_lease_without_reapplying_output(self) -> None:
        gateway = output_gateway()
        gateway._digital_output_control({"cycle": cycle(1), "output": {"index": 1, "value": True}}, context(5_000))
        calls_after_command = gateway._simulator.call.call_count

        response = gateway._digital_output_control({"cycle": cycle(2, "keep", state_revision=1)}, context(9_000))

        self.assertEqual(response["status"], "applied")
        self.assertEqual(response["channel_index"], 1)
        self.assertEqual(gateway._digital_output_expiry_ns, {1: 9_000})
        self.assertEqual(gateway._simulator.call.call_count, calls_after_command)

    def test_gateway_rejects_invalid_keep_cycles(self) -> None:
        cases = {
            "no established state": ([], {"cycle": cycle(1, "keep", state_revision=1)}),
            "wrong revision": (
                [{"cycle": cycle(1), "output": {"index": 1, "value": True}}],
                {"cycle": cycle(2, "keep", state_revision=2)},
            ),
            "carries output": (
                [{"cycle": cycle(1), "output": {"index": 1, "value": True}}],
                {"cycle": cycle(2, "keep", state_revision=1), "output": {"index": 1, "value": True}},
            ),
            "other generation": (
                [{"cycle": cycle(1), "output": {"index": 1, "value": True}}],
                {"cycle": cycle(1, "keep", state_revision=1, generation=11)},
            ),
        }
        for label, (setup, keep_request) in cases.items():
            with self.subTest(case=label):
                gateway = output_gateway()
                for request in setup:
                    self.assertEqual(gateway._digital_output_control(request, context())["status"], "applied")
                expiry_before = dict(gateway._digital_output_expiry_ns)

                response = gateway._digital_output_control(keep_request, context(9_000))

                self.assertEqual(response["status"], "rejected")
                self.assertEqual(response["cycle"], keep_request["cycle"])
                self.assertIn("detail", response)
                self.assertEqual(gateway._digital_output_expiry_ns, expiry_before)

    def test_gateway_rejects_out_of_order_and_stale_cycles_without_effect(self) -> None:
        gateway = output_gateway()
        gateway._digital_output_control({"cycle": cycle(2), "output": {"index": 1, "value": True}}, context())
        calls_after_command = gateway._simulator.call.call_count

        for request in (
            {"cycle": cycle(2, state_revision=3), "output": {"index": 1, "value": False}},
            {"cycle": cycle(1, state_revision=3), "output": {"index": 1, "value": False}},
            {"cycle": cycle(9, generation=9), "output": {"index": 1, "value": False}},
            {"cycle": cycle(3, state_revision=2), "output": {"index": 1, "value": False}},
            {"cycle": cycle(4, "sample", state_revision=0)},
        ):
            with self.subTest(request=request):
                response = gateway._digital_output_control(request, context())
                self.assertEqual(response["status"], "rejected")
                self.assertEqual(response["channel_index"], 1)
        self.assertTrue(gateway._digital_outputs[1])
        self.assertEqual(gateway._simulator.call.call_count, calls_after_command)

    def test_gateway_rejects_expired_requests_before_dispatch(self) -> None:
        gateway = output_gateway(now_ns=6_000)

        response = gateway._digital_output_control(
            {"cycle": cycle(1), "output": {"index": 1, "value": True}}, context(5_000))

        self.assertEqual(response["status"], "rejected")
        gateway._simulator.call.assert_not_called()
        self.assertEqual(gateway._digital_output_expiry_ns, {})

    def test_gateway_requires_cycle_and_transport_source(self) -> None:
        gateway = output_gateway()
        with self.assertRaises(ValueError):
            gateway._digital_output_control({"output": {"index": 1, "value": True}}, context())
        with self.assertRaises(ValueError):
            gateway._digital_output_control(
                {"cycle": cycle(1), "output": {"index": 1, "value": True}}, SimpleNamespace(valid_until_sync_ns=5_000))

    def test_gateway_arms_lease_before_driver_acknowledgement(self) -> None:
        gateway = output_gateway(now_ns=100)
        gateway._apply_digital_output = Mock(side_effect=RuntimeError("acknowledgement lost"))

        response = gateway._digital_output_control(
            {"cycle": cycle(1), "output": {"index": 1, "value": True}}, context(123))

        self.assertEqual(response["status"], "device_error")
        self.assertIn("acknowledgement lost", response["detail"])
        self.assertEqual(gateway._digital_output_expiry_ns, {1: 123})
        self.assertIsNone(gateway._digital_output_hold)

    def test_gateway_shutdown_forces_leased_output_off(self) -> None:
        gateway = output_gateway()
        gateway._digital_outputs = {1: True}
        gateway._digital_output_expiry_ns = {1: 123}

        gateway._stop_digital_output_watchdog()

        self.assertFalse(gateway._digital_outputs[1])
        self.assertEqual(gateway._digital_output_expiry_ns, {})

    def test_no_command_can_switch_an_output_on_when_the_gateway_stops(self) -> None:
        for hook in ("on_pause", "on_stop", "on_reset", "on_terminate"):
            with self.subTest(hook=hook):
                gateway = output_gateway(now_ns=1_000)
                gateway._speaker = Mock()
                gateway._start_digital_output_watchdog()
                watchdog = gateway._digital_watchdog_thread
                sequence = iter(range(1, 9))
                replies: list[str] = []

                def command() -> None:
                    request = {"cycle": cycle(next(sequence)), "output": {"index": 1, "value": True}}
                    replies.append(gateway._digital_output_control(request, context())["status"])

                def close_control_server() -> None:
                    self.assertTrue(watchdog.is_alive(), "commands can arrive until the server is closed")
                    command()

                command()
                gateway.stop_control_server = Mock(side_effect=close_control_server)
                self.assertTrue(getattr(gateway, hook)())
                command()  # A request that was already running when the server closed.
                with self.assertRaisesRegex(RuntimeError, "switched off until the gateway starts"):
                    gateway._set_digital_output({"index": 0, "value": True})

                self.assertEqual(replies, ["applied", "applied", "rejected"])
                self.assertEqual(gateway._digital_outputs, {1: False})
                self.assertEqual(gateway._digital_output_expiry_ns, {})

                gateway.start_control_server = Mock(side_effect=command)
                gateway.on_resume()
                self.assertEqual(replies[-1], "applied")
                self.assertTrue(gateway._digital_watchdog_thread.is_alive())
                gateway._stop_digital_output_watchdog()

    def test_gateway_watchdog_forces_expired_control_output_off_and_blocks_keep(self) -> None:
        gateway = output_gateway(now_ns=1_000)
        gateway._digital_output_control({"cycle": cycle(1), "output": {"index": 1, "value": True}}, context(1_500))
        self.assertTrue(gateway._digital_outputs[1])
        gateway.now_ns.return_value = 2_000

        gateway._start_digital_output_watchdog()
        deadline = time.monotonic() + 0.5
        while gateway._digital_outputs[1] and time.monotonic() < deadline:
            time.sleep(0.005)
        gateway._stop_digital_output_watchdog()

        self.assertFalse(gateway._digital_outputs[1])
        gateway.logger.warning.assert_called_once()
        keep = gateway._digital_output_control({"cycle": cycle(2, "keep", state_revision=1)}, context(9_000))
        self.assertEqual(keep["status"], "rejected")
        self.assertFalse(gateway._digital_outputs[1])


if __name__ == "__main__":
    unittest.main()
