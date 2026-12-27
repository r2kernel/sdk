"""The burner sound on its way: incinerator, ``speaker_cycle``, gateway, simulated sound device."""
from __future__ import annotations

import base64
from http.client import HTTPConnection
import json
from pathlib import Path
import sys
import threading
import time
from types import SimpleNamespace
import unittest
from unittest.mock import Mock, patch
from urllib.request import urlopen

ROOT = Path(__file__).resolve().parents[1]
for _relative in ("subsystems/component.incinerator", "subsystems/gateway.device_gateway", "lib", "simulator"):
    if str(ROOT / _relative) not in sys.path:
        sys.path.insert(0, str(ROOT / _relative))

from arena_server import ArenaServer  # noqa: E402
from burn_sound import BurnSound, make_burn_sound  # noqa: E402
from device_gateway import SimulatorClient  # noqa: E402
from sound_output import SoundOutput  # noqa: E402
from speaker_output import SpeakerOutput  # noqa: E402
from speaker_playback import SPEAKER_FORMAT, make_block  # noqa: E402

OWNER = "component.incinerator"


def wait_until(condition, timeout_s: float = 5.0) -> bool:
    deadline = time.monotonic() + timeout_s
    while not condition():
        if time.monotonic() > deadline:
            return False
        time.sleep(0.005)
    return True


class Rig:
    """An incinerator sound and a gateway speaker, connected by a function call instead of a Control."""

    def __init__(self, sound: bytes | None = None) -> None:
        self.output = SoundOutput("run-1", history_s=60.0)
        self.simulator = SimpleNamespace(call=Mock(side_effect=self._call), health=Mock(return_value={"ok": True}))
        self.gateway = SimpleNamespace(
            now_ns=time.time_ns, logger=Mock(), validate_control_authority=Mock(side_effect=self._authority))
        self.speaker = SpeakerOutput(self.gateway, self.simulator)
        self.component = SimpleNamespace(
            now_ns=time.time_ns, logger=Mock(), resolve_runtime_binding=Mock(return_value=object()),
            transact_bound_control=Mock(side_effect=self._transact))
        self.sound = BurnSound(self.component)
        if sound is not None:
            self.sound._sound = sound

    @staticmethod
    def _authority(interface, context):
        if interface != "speaker" or context.source_subsystem != OWNER:
            raise ValueError("another component is bound")
        return {"source": OWNER}

    def _call(self, operation, params):
        assert operation == "play_sound"
        return self.output.play(params)

    def _transact(self, *, value, timing, **_options):
        try:
            return {"ok": True, "result": self.serve(value, timing["valid_for_ns"])}
        except ValueError as exc:
            return {"ok": False, "error_message": str(exc)}

    def serve(self, request, valid_for_ns=1_000_000_000, source=OWNER):
        return self.speaker.control(request, SimpleNamespace(
            source_subsystem=source, valid_until_sync_ns=time.time_ns() + valid_for_ns))

    def played(self) -> bytes:
        return base64.b64decode(self.output.read("run-1", 0)["payload"])

    def actions(self) -> list[str]:
        return [call.kwargs["value"]["action"] for call in self.component.transact_bound_control.call_args_list]

    def __enter__(self) -> "Rig":
        self.speaker.start()
        self.sound.start()
        return self

    def __exit__(self, *_exc) -> None:
        self.sound.stop()
        self.speaker.stop()


def play_request(sequence: int, *, first: int = 0, count: int = 1600, playback: str = "a") -> dict:
    return {
        "cycle": {"generation": 1, "sequence": sequence, "intent": "command", "state_revision": sequence},
        "action": "play",
        "playback_id": playback,
        "block": make_block(SPEAKER_FORMAT, first, b"\1\0" * count),
    }


class BurnSoundTest(unittest.TestCase):
    def test_the_sound_device_plays_exactly_what_the_incinerator_computed(self) -> None:
        with Rig() as rig:
            rig.sound.play()
            self.assertTrue(wait_until(lambda: rig.actions()[-1:] == ["stop"]))
        played = rig.played()
        self.assertEqual(played[: len(make_burn_sound())], make_burn_sound())
        self.assertEqual(played[len(make_burn_sound()):].strip(b"\0"), b"")
        rig.component.logger.warning.assert_not_called()
        rig.gateway.logger.warning.assert_not_called()

    def test_a_new_burn_starts_the_sound_again(self) -> None:
        with Rig() as rig:
            rig.sound.play()
            self.assertTrue(wait_until(lambda: len(rig.played()) > 3200))
            rig.sound.play()
            self.assertTrue(wait_until(lambda: rig.actions()[-1:] == ["stop"]))
        played = rig.played()
        start = played.index(make_burn_sound()[:3200], 3200)
        self.assertLess(start, len(make_burn_sound()) - 3200)
        self.assertEqual(played[start: start + len(make_burn_sound())], make_burn_sound())
        self.assertEqual(rig.actions().count("stop"), 1)

    def test_a_terminated_incinerator_silences_the_speaker(self) -> None:
        with Rig() as rig:
            rig.sound.play()
            self.assertTrue(wait_until(lambda: len(rig.played()) > 3200))
            rig.sound.stop()
            self.assertEqual(rig.actions()[-1], "stop")
            time.sleep(0.1)
            length = len(rig.played())
            time.sleep(0.2)
            self.assertEqual(len(rig.played()), length)
        self.assertLess(length, len(make_burn_sound()))

    def test_without_a_speaker_burns_are_silent_and_the_reason_is_logged_once(self) -> None:
        with Rig() as rig:
            rig.component.resolve_runtime_binding.return_value = None
            for burn in range(1, 4):
                rig.sound.play()
                self.assertTrue(wait_until(lambda: rig.component.resolve_runtime_binding.call_count == burn))
        rig.component.transact_bound_control.assert_not_called()
        rig.component.logger.warning.assert_called_once_with("Sound", "no speaker is bound, so burns are silent")

    def test_a_speaker_that_does_not_answer_is_given_up(self) -> None:
        with Rig() as rig:
            rig.component.transact_bound_control.side_effect = lambda **_: {"ok": False, "error_message": "timeout"}
            rig.sound.play()
            self.assertTrue(wait_until(lambda: rig.component.logger.warning.called))
            self.assertEqual(rig.component.transact_bound_control.call_count, 3)
        rig.component.logger.warning.assert_called_once_with(
            "Sound", "the burn has no sound: the speaker does not answer")

    def test_lost_answers_neither_repeat_nor_skip_a_part_of_the_sound(self) -> None:
        with Rig() as rig:
            answers = iter([True, False, True, True, False])

            def transact(**options):
                response = rig._transact(**options)
                return response if next(answers, True) else {"ok": False, "error_message": "timeout"}

            rig.component.transact_bound_control.side_effect = transact
            rig.sound.play()
            self.assertTrue(wait_until(lambda: rig.actions()[-1:] == ["stop"]))
        self.assertEqual(rig.played()[: len(make_burn_sound())], make_burn_sound())


class SpeakerOutputTest(unittest.TestCase):
    def setUp(self) -> None:
        self.rig = Rig()

    def test_only_the_bound_component_plays_and_each_cycle_counts_once(self) -> None:
        with self.assertRaisesRegex(ValueError, "another component"):
            self.rig.serve(play_request(1), source="component.other")
        self.assertEqual(self.rig.serve(play_request(1))["status"], "applied")
        with self.assertRaisesRegex(ValueError, "strictly increase"):
            self.rig.serve(play_request(1))
        with self.assertRaisesRegex(ValueError, "expired"):
            self.rig.serve(play_request(2, first=1600), valid_for_ns=-1)
        for wrong in (None, {}, {**play_request(3), "cycle": {"generation": 1}}):
            with self.assertRaises(ValueError):
                self.rig.serve(wrong)
        answer = self.rig.serve(play_request(4, first=1600))
        self.assertEqual((answer["status"], answer["queued_frames"]), ("applied", 3200))

    def test_a_silent_consumer_ends_the_playback(self) -> None:
        with patch("speaker_output.MAX_UPDATE_GAP_NS", 100_000_000):
            rig = Rig()
        rig.speaker.start()
        try:
            rig.serve(play_request(1, count=16_000))
            self.assertTrue(wait_until(lambda: rig.gateway.logger.warning.called))
            time.sleep(0.1)
            length = len(rig.played())
            self.assertLess(length, 32_000)
            time.sleep(0.1)
            self.assertEqual(len(rig.played()), length)
        finally:
            rig.speaker.stop()

    def test_a_failed_sound_device_is_reported_and_used_again_when_it_is_back(self) -> None:
        rig = self.rig
        with patch("speaker_output.REOPEN_PERIOD_S", 0.05):
            rig.speaker.start()
            try:
                rig.simulator.call.side_effect = RuntimeError("unplugged")
                rig.simulator.health.side_effect = RuntimeError("unplugged")
                rig.serve(play_request(1))
                self.assertTrue(wait_until(lambda: rig.gateway.logger.warning.called))
                answer = rig.serve(play_request(2))
                self.assertEqual((answer["status"], answer["detail"]), ("device_error", "unplugged"))
                rig.simulator.call.side_effect = rig._call
                time.sleep(0.5)
                rig.simulator.call.reset_mock()
                rig.simulator.health.side_effect = None
                self.assertTrue(wait_until(lambda: rig.gateway.logger.info.called))
                self.assertEqual(rig.serve(play_request(3))["status"], "applied")
                self.assertTrue(wait_until(rig.played))
                # The time without a device is not played as silence.
                first = base64.b64decode(rig.simulator.call.call_args_list[0].args[1]["payload"])
                self.assertLess(len(first) / 2 / SPEAKER_FORMAT["sample_rate_hz"], 0.4)
            finally:
                rig.speaker.stop()


class SoundOutputTest(unittest.TestCase):
    @staticmethod
    def play(output: SoundOutput, audio: bytes) -> None:
        output.play({"format": SPEAKER_FORMAT, "payload": base64.b64encode(audio).decode()})

    def test_a_listener_hears_everything_from_when_it_joined(self) -> None:
        output = SoundOutput("run-1", history_s=0.01)  # 160 audio frames
        self.play(output, b"\1\0" * 100)
        joined = output.read()
        self.assertEqual((joined["session_id"], joined["first_frame_index"], joined["frame_count"]), ("run-1", 100, 0))
        self.play(output, b"\2\0" * 60)
        self.play(output, b"\3\0" * 60)
        answer = output.read("run-1", 130)
        self.assertEqual((answer["first_frame_index"], answer["frame_count"]), (130, 90))
        self.assertEqual(base64.b64decode(answer["payload"]), b"\2\0" * 30 + b"\3\0" * 60)
        self.play(output, b"\4\0" * 100)
        # Only the last 160 audio frames are kept, so a slow listener goes on with the oldest of them.
        self.assertEqual(output.read("run-1", 0)["first_frame_index"], 160)
        for stranger in (("run-0", 0), ("run-1", 9999), ("run-1", None)):
            self.assertEqual(output.read(*stranger)["frame_count"], 0)

    def test_wrong_audio_is_refused(self) -> None:
        output = SoundOutput("run-1")
        for wrong in (None, {"payload": "AAA="}, {"format": SPEAKER_FORMAT}, {"format": SPEAKER_FORMAT, "payload": "AA=="},
                      {"format": SPEAKER_FORMAT, "payload": "?"}, {"format": SPEAKER_FORMAT, "payload": 7}):
            with self.subTest(wrong), self.assertRaises(ValueError):
                output.play(wrong)

    def test_the_simulator_serves_the_sound_over_http(self) -> None:
        with ArenaServer(("127.0.0.1", 0), quiet=True) as server:
            thread = threading.Thread(target=server.serve_forever, kwargs={"poll_interval": 0.02})
            thread.start()
            try:
                url = f"http://127.0.0.1:{server.server_port}"

                def listen(query: str = "") -> dict:
                    with urlopen(f"{url}/sound{query}", timeout=2) as response:
                        return json.load(response)

                joined = listen()
                SimulatorClient(url).call("play_sound", {"format": SPEAKER_FORMAT, "payload": "AQACAA=="})
                answer = listen(f"?session={joined['session_id']}&next={joined['first_frame_index']}")
                self.assertEqual((answer["frame_count"], answer["payload"]), (2, "AQACAA=="))
                with self.assertRaisesRegex(RuntimeError, "400"):
                    SimulatorClient(url).call("play_sound", {"format": SPEAKER_FORMAT, "payload": "AQ=="})
                self.assertEqual(listen(f"?session={joined['session_id']}&next={'9' * 5000}")["frame_count"], 0)
            finally:
                server.shutdown()
                thread.join()

    def test_the_simulator_answers_programs_and_its_viewer_only(self) -> None:
        # Any web page can send a request to this computer. The simulator has no login.
        with ArenaServer(("127.0.0.1", 0), quiet=True) as server:
            thread = threading.Thread(target=server.serve_forever, kwargs={"poll_interval": 0.02})
            thread.start()
            port = server.server_port

            def answer(method: str, path: str, body: bytes = b"", **headers: str):
                connection = HTTPConnection("127.0.0.1", port, timeout=2)
                connection.request(method, path, body or None, headers)
                response = connection.getresponse()
                connection.close()
                return response.status, response.headers.get("access-control-allow-origin")

            try:
                viewer = "http://localhost:8091"
                self.assertEqual(answer("POST", "/reset"), (200, None))
                for method in ("OPTIONS", "POST"):
                    self.assertIn(answer(method, "/reset", Origin=viewer), ((200, viewer), (204, viewer)))
                for headers in ({"Origin": "https://example.com"}, {"Origin": "null"}, {"Host": f"example.com:{port}"}):
                    for method, path in (("OPTIONS", "/reset"), ("POST", "/reset"), ("GET", "/state")):
                        with self.subTest(headers=headers, method=method):
                            self.assertEqual(answer(method, path, **headers), (403, None))
                self.assertEqual(answer("POST", "/play_sound", **{"Content-Length": str(1 << 30)}), (400, None))
            finally:
                server.shutdown()
                thread.join()


if __name__ == "__main__":
    unittest.main()
