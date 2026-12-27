"""The speaker of the gateway: the ``speaker_cycle`` Control and the thread that runs the sound device.

The queue rules of ``api.media.speaker.v1`` are in ``lib/speaker_playback.py``.
The sound device of this robot is a part of the simulator, and the browser makes
it audible. With real hardware, only ``_play_out`` and ``_reopen`` would change.
"""

from __future__ import annotations

import base64
import threading
import time
from typing import Any

from control_cycles import ControlCycleOrdering, parse_control_cycle
from speaker_playback import SPEAKER_FORMAT, SpeakerDevice

# One second of audio fits into the queue. A consumer that is silent for half a
# second ends its playback.
QUEUE_FRAMES = SPEAKER_FORMAT["sample_rate_hz"]
MAX_UPDATE_GAP_NS = 500_000_000
DEVICE_PERIOD_S = 0.04
REOPEN_PERIOD_S = 1.0


class SpeakerOutput:
    """Serve one speaker. A request only fills the queue; the device thread plays it."""

    def __init__(self, gateway: Any, simulator: Any, *, interface: str = "speaker") -> None:
        self._gateway = gateway
        self._simulator = simulator
        self._interface = interface
        self._device = SpeakerDevice(SPEAKER_FORMAT, queue_frames=QUEUE_FRAMES, max_gap_ns=MAX_UPDATE_GAP_NS)
        self._ordering = ControlCycleOrdering()
        self._lock = threading.Lock()
        self._stopped = threading.Event()
        self._thread: threading.Thread | None = None

    def start(self) -> None:
        self._stopped.clear()
        self._thread = threading.Thread(target=self._run_device, name="speaker-device", daemon=True)
        self._thread.start()

    def stop(self) -> None:
        self._stopped.set()
        if self._thread is not None:
            self._thread.join(timeout=2.0)
        self._thread = None
        with self._lock:
            self._device.stop()

    def control(self, params: dict[str, Any] | None, context: Any = None) -> dict[str, Any]:
        """Answer one ``speaker_cycle`` request of the component that is bound to the speaker."""
        # A speaker has one owner. Two components would cut off each other's audio.
        owner = self._gateway.validate_control_authority(self._interface, context)["source"]
        if not isinstance(params, dict):
            raise ValueError("speaker_cycle request must be an object")
        cycle = parse_control_cycle(params.get("cycle"), label="speaker")
        with self._lock:
            refusal = self._ordering.admit(owner, cycle)
            if refusal is not None:
                raise ValueError(refusal)
            # The request may have waited, so check its validity directly before the effect.
            if self._gateway.now_ns() >= context.valid_until_sync_ns:
                raise ValueError("speaker request expired before its effect")
            return self._device.control(owner, params, time.monotonic_ns())

    def _run_device(self) -> None:
        """Take audio from the queue at the pace of the device, and silence a playback that nobody refreshes."""
        rate = SPEAKER_FORMAT["sample_rate_hz"]
        taken_until_ns = time.monotonic_ns()
        while not self._stopped.wait(DEVICE_PERIOD_S):
            now_ns = time.monotonic_ns()
            frames = (now_ns - taken_until_ns) * rate // 1_000_000_000
            taken_until_ns += frames * 1_000_000_000 // rate
            with self._lock:
                expired = self._device.expire(now_ns)
                sound = self._device.take(frames) if self._device.active else b""
            if expired:
                self._gateway.logger.warning("Speaker", "the consumer is silent; the playback has ended")
            if sound and not self._play_out(sound):
                self._reopen()
                taken_until_ns = time.monotonic_ns()  # The device played nothing in the meantime.

    def _play_out(self, sound: bytes) -> bool:
        """Hand the audio to the device, outside the lock, so a slow device never delays a request."""
        try:
            self._simulator.call(
                "play_sound", {"format": SPEAKER_FORMAT, "payload": base64.b64encode(sound).decode("ascii")}
            )
        except RuntimeError as exc:
            with self._lock:
                self._device.fault = str(exc)
                self._device.stop()
            self._gateway.logger.warning("Speaker", f"the sound device failed: {exc}")
            return False
        return True

    def _reopen(self) -> None:
        """Until the device is back, every request gets ``device_error``."""
        while not self._stopped.wait(REOPEN_PERIOD_S):
            try:
                self._simulator.health()
            except RuntimeError:
                continue
            with self._lock:
                self._device.fault = ""
            self._gateway.logger.info("Speaker", "the sound device is back")
            return
