"""Both sides of ``api.media.speaker.v1``: the queue of the device and its consumer.

``SpeakerDevice`` holds the provider rules. It plays only while its consumer
refreshes it, so a consumer that dies never leaves a sound behind. ``Player`` is
the consumer. It keeps the queue filled and follows what the device has played.
Neither of them sends anything or knows the transport.
"""

from __future__ import annotations

from array import array
from typing import Any

# The speaker of the simulated robot: 16 kHz, one channel, 16-bit samples.
SPEAKER_FORMAT = {"sample_rate_hz": 16_000, "channel_count": 1, "sample_format": "s16le"}
SAMPLE_BYTES = {"s16le": 2, "f32le": 4}


def frame_bytes(audio_format: dict[str, Any]) -> int:
    """Size of one audio frame, which is one sample of every channel."""
    return SAMPLE_BYTES[audio_format["sample_format"]] * audio_format["channel_count"]


def make_block(audio_format: dict[str, Any], first: int, payload: bytes) -> dict[str, Any]:
    return {
        "format": audio_format,
        "first_frame_index": first,
        "frame_count": len(payload) // frame_bytes(audio_format),
        "payload_bytes": bytes(payload),
    }


def is_consistent(block: dict[str, Any]) -> bool:
    """Return whether the block has exactly the audio that it declares."""
    audio_format = block["format"]
    return (
        audio_format["sample_format"] in SAMPLE_BYTES
        and audio_format["channel_count"] > 0
        and block["frame_count"] > 0
        and len(block["payload_bytes"]) == block["frame_count"] * frame_bytes(audio_format)
    )


class SpeakerDevice:
    """Provider side: the queue of one output device, which plays only while its consumer refreshes it.

    Callers serialize access. They check the owner, the order and the validity of
    a request first, call ``expire`` often and ``take`` at the pace of the device.
    """

    def __init__(self, audio_format: dict[str, Any], *, queue_frames: int, max_gap_ns: int) -> None:
        self.format = audio_format
        self.fault = ""
        self.active = False
        self._queue_frames = queue_frames
        self._max_gap_ns = max_gap_ns
        self._size = frame_bytes(audio_format)
        self._queue = bytearray()
        self._held: tuple[str, int, int] | None = None  # source, generation, revision
        self._playback: dict[str, str] = {}
        self._played = 0
        self._gaps = 0
        self._gain = 1.0
        self._deadline_ns = 0

    def control(self, source: str, request: dict[str, Any], now_ns: int) -> dict[str, Any]:
        """Answer one ``SpeakerControlRequest``."""
        self.expire(now_ns)
        cycle, action = request["cycle"], request["action"]
        if action == "stop":
            self.stop()  # never refused, whatever else the request contains
            return self._answer(cycle, *(("device_error", self.fault) if self.fault else ("applied",)))
        if self.fault:
            return self._answer(cycle, "device_error", self.fault)
        if (action, cycle["intent"]) == ("continue_output", "keep"):
            status, detail = self._continue(source, request)
        elif (action, cycle["intent"]) == ("play", "command"):
            status, detail = self._play(source, request)
        else:
            status, detail = "rejected", "the action does not fit the intent of the cycle"
        if status in ("applied", "buffer_full"):
            self._deadline_ns = now_ns + self._max_gap_ns
        return self._answer(cycle, status, detail)

    def _continue(self, source: str, request: dict[str, Any]) -> tuple[str, str | None]:
        cycle = request["cycle"]
        if "block" in request or "gain" in request:
            return "rejected", "a keep cycle carries neither audio nor gain"
        if not self.active or self._held != (source, cycle["generation"], cycle["state_revision"]):
            return "rejected", "this playback is not held; send play"
        return "applied", None

    def _play(self, source: str, request: dict[str, Any]) -> tuple[str, str | None]:
        cycle, block, gain = request["cycle"], request.get("block"), request.get("gain")
        playback, owner = request.get("playback_id"), (source, cycle["generation"])
        if not playback or block is None:
            return "rejected", "play needs a playback_id and a block"
        if not is_consistent(block):
            return "rejected", "the block does not have the audio that it declares"
        if gain is not None and not 0.0 <= gain <= 1.0:  # also refuses NaN
            return "rejected", "gain is outside 0 to 1"
        if block["format"] != self.format:
            return "unsupported_format", None
        if block["frame_count"] > self._queue_frames:
            return "rejected", f"a block has at most {self._queue_frames} audio frames"
        if self._held and self._held[:2] == owner and cycle["state_revision"] <= self._held[2]:
            return "rejected", "a new command needs a higher state_revision"
        is_new = not self.active or self._playback != {"playback_id": playback}
        expected = 0 if is_new else self._played + self._queued()
        if block["first_frame_index"] != expected:
            return "rejected", "this playback has ended" if is_new else f"the next block starts at {expected}"
        if is_new:
            self._queue.clear()
            self.active, self._playback = True, {"playback_id": playback}
            self._played, self._gaps, self._gain = 0, 0, 1.0
        elif self._queued() + block["frame_count"] > self._queue_frames:
            return "buffer_full", None
        if self._played and not self._queue:
            self._gaps += 1
        self._gain = self._gain if gain is None else gain
        self._queue += block["payload_bytes"]
        self._held = (*owner, cycle["state_revision"])
        return "applied", None

    def _queued(self) -> int:
        return len(self._queue) // self._size

    def _answer(self, cycle: dict[str, Any], status: str, detail: str | None = None) -> dict[str, Any]:
        response = {
            "cycle": cycle,
            "status": status,
            "active": self.active,
            **self._playback,
            "played_frames": self._played,
            "queued_frames": self._queued(),
            "gap_count": self._gaps,
        }
        if detail:
            response["detail"] = detail
        if status == "unsupported_format":
            response["supported_format"] = self.format
        return response

    def expire(self, now_ns: int) -> bool:
        """End a playback that nobody refreshes. Call this often, also when no request arrives."""
        if not self.active or now_ns < self._deadline_ns:
            return False
        self.stop()
        return True

    def stop(self) -> None:
        """Silence at once. Only a new playback makes a sound again."""
        self.active, self._held = False, None
        self._queue.clear()

    def take(self, frames: int) -> bytes:
        """What the output device plays next, with silence when the queue is empty."""
        payload = self._queue[: frames * self._size]
        del self._queue[: len(payload)]
        self._played += len(payload) // self._size
        sound = bytes(payload) if self._gain == 1.0 else _scaled(payload, self.format, self._gain)
        return sound.ljust(frames * self._size, b"\0")


def _scaled(payload: bytes | bytearray, audio_format: dict[str, Any], gain: float) -> bytes:
    is_integer = audio_format["sample_format"] == "s16le"
    values = array("h" if is_integer else "f", bytes(payload))
    return array(values.typecode, [round(value * gain) if is_integer else value * gain for value in values]).tobytes()


class PlaybackEnded(RuntimeError):
    """The device no longer plays this audio, for example after a silence of the consumer."""


class Player:
    """Consumer side: plays audio and keeps the queue of the device filled up to ``ahead_frames``.

    The first block already fills the queue, so a delay at the start is not heard either.
    """

    def __init__(self, generation: int, audio_format: dict[str, Any], *, ahead_frames: int) -> None:
        self.format = audio_format
        self._ahead_frames = ahead_frames
        self._cycle = {"generation": generation, "sequence": 0, "intent": "command", "state_revision": 0}
        self._revision = 0
        self.begin("", b"")

    def begin(self, playback_id: str, audio: bytes) -> None:
        """Play ``audio`` next. Its first block ends another playback on the device."""
        self.playback_id = playback_id
        self._audio = audio
        self.played = self.gaps = self._queued = 0
        self._held: int | None = None  # revision of the last command that the device confirmed
        self._open: int | None = None  # revision of a command whose answer is missing

    @property
    def is_played(self) -> bool:
        return self.played * frame_bytes(self.format) >= len(self._audio)

    def request(self) -> dict[str, Any]:
        """The next block, or a keep cycle when the device has enough."""
        if self._open is not None:
            # Only a keep cycle tells whether the block arrived. Sending it again could play it twice.
            return self._keep(self._open)
        size, first = frame_bytes(self.format), self.played + self._queued
        audio = self._audio[first * size : (self.played + self._ahead_frames) * size]
        if self._held is not None and not audio:
            return self._keep(self._held)
        self._revision += 1
        self._open = self._revision
        return {
            "cycle": self._new_cycle("command", self._revision),
            "action": "play",
            "playback_id": self.playback_id,
            "block": make_block(self.format, first, audio),
        }

    def stop(self) -> dict[str, Any]:
        self._revision += 1
        return {"cycle": self._new_cycle("command", self._revision), "action": "stop"}

    def _keep(self, revision: int) -> dict[str, Any]:
        return {"cycle": self._new_cycle("keep", revision), "action": "continue_output"}

    def _new_cycle(self, intent: str, revision: int) -> dict[str, Any]:
        self._cycle = {
            **self._cycle,
            "sequence": self._cycle["sequence"] + 1,
            "intent": intent,
            "state_revision": revision,
        }
        return self._cycle

    def accept(self, request: dict[str, Any], response: dict[str, Any]) -> None:
        """Follow the counts of the device. Raise ``PlaybackEnded`` when it no longer plays this audio."""
        if response["cycle"] != request["cycle"]:
            raise RuntimeError("The response belongs to another cycle")
        status, detail = response["status"], response.get("detail")
        if status in ("device_error", "unsupported_format"):
            raise RuntimeError(detail or status)
        if response.get("playback_id") == self.playback_id:
            self.played = response["played_frames"]
            self._queued = response["queued_frames"]
            self.gaps = response["gap_count"]
        was_open = request["action"] == "continue_output" and self._open is not None
        self._open = None
        if request["action"] == "stop" or status == "buffer_full":
            return
        if status == "applied":
            self._held = request["cycle"]["state_revision"]
        elif not was_open or not (response["active"] or self._held is None):
            raise PlaybackEnded(detail or status)
        # Otherwise the block did not arrive, and the next request carries it again.
