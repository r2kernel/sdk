"""The sound of the burner, played through ``api.media.speaker.v1`` while the incinerator works.

The speaker is optional. A thread of its own plays the sound, so a missing, busy
or broken speaker neither delays nor fails a burn.
"""

from __future__ import annotations

from array import array
import math
import random
import threading
import time
from typing import Any

from common import extract_payload, response_ok
from speaker_playback import SPEAKER_FORMAT, Player
from standard_types import SPEAKER_CONTROL_REQUEST, SPEAKER_CONTROL_RESPONSE

PERIOD_MS = 100.0
DEADLINE_MS = 200.0
# The queue of the speaker is this far ahead, which covers the delay of a lost request.
AHEAD_FRAMES = SPEAKER_FORMAT["sample_rate_hz"] * 4 // 10
MAX_MISSED_REQUESTS = 3


def make_burn_sound(seconds: float = 1.5) -> bytes:
    """Compute a burner that ignites, roars and crackles. The result is the same every time."""
    rate = SPEAKER_FORMAT["sample_rate_hz"]
    frames = round(seconds * rate)
    noise = random.Random(1)
    crackles = {noise.randrange(frames) for _ in range(round(40 * seconds))}
    samples = array("h")
    roar = crackle = 0.0
    for frame in range(frames):
        white = noise.uniform(-1.0, 1.0)
        roar += 0.06 * (white - roar)  # low-pass filter: only the deep part of the noise is left
        crackle = 0.5 if frame in crackles else crackle * 0.985
        time_s = frame / rate
        loudness = min(1.0, time_s / 0.08) * min(1.0, (seconds - time_s) / 0.6)
        flicker = 1.0 + 0.3 * math.sin(2 * math.pi * 11.0 * time_s)
        value = loudness * (2.2 * flicker * roar + crackle * white)
        samples.append(round(32767 * max(-0.9, min(0.9, value))))
    return samples.tobytes()


class BurnSound:
    """Play one sound in the background. A new burn starts it again."""

    def __init__(self, component: Any, *, binding: str = "speaker") -> None:
        self._component = component
        self._binding = binding
        self._sound = make_burn_sound()
        self._wanted = threading.Event()
        self._stopped = False
        self._thread: threading.Thread | None = None
        self._count = 0
        self._reported = ""

    def start(self) -> None:
        self._stopped = False
        self._wanted.clear()
        self._player = Player(max(1, int(self._component.now_ns())), SPEAKER_FORMAT, ahead_frames=AHEAD_FRAMES)
        self._thread = threading.Thread(target=self._run, name="burn-sound", daemon=True)
        self._thread.start()

    def play(self) -> None:
        """Return at once. The thread does the rest."""
        self._wanted.set()

    def stop(self) -> None:
        self._stopped = True
        self._wanted.set()
        if self._thread is not None:
            self._thread.join(timeout=1.0)
        self._thread = None

    def _run(self) -> None:
        while self._wanted.wait() and not self._stopped:
            self._wanted.clear()
            try:
                if self._component.resolve_runtime_binding(self._binding) is None:
                    self._report("no speaker is bound, so burns are silent")
                    continue
                self._play_once()
                self._reported = ""
            except Exception as exc:  # The burn goes on without its sound.
                self._report(f"the burn has no sound: {exc}")

    def _report(self, message: str) -> None:
        """Log a reason once, not again with every burn."""
        if message != self._reported:
            self._reported = message
            self._component.logger.warning("Sound", message)

    def _play_once(self) -> None:
        self._count += 1
        self._player.begin(f"burn-{self._count}", self._sound)
        missed = 0
        # Keep refreshing until everything is played, also after the last block.
        while not self._player.is_played and not self._wanted.is_set():
            next_request = time.monotonic() + PERIOD_MS / 1000.0
            missed = 0 if self._exchange(self._player.request()) else missed + 1
            if missed == MAX_MISSED_REQUESTS:
                raise RuntimeError("the speaker does not answer")
            self._wanted.wait(max(0.0, next_request - time.monotonic()))
        if self._stopped or not self._wanted.is_set():
            self._exchange(self._player.stop())
        # Otherwise a new burn waits. Its first block replaces this playback.

    def _exchange(self, request: dict[str, Any]) -> bool:
        """Send one request. After a missing answer, the player finds out whether its block arrived."""
        response = self._component.transact_bound_control(
            binding=self._binding,
            topic="speaker_cycle",
            type="bytes",
            value=request,
            period_ms=PERIOD_MS,
            deadline_ms=DEADLINE_MS,
            request_type=SPEAKER_CONTROL_REQUEST,
            response_type=SPEAKER_CONTROL_RESPONSE,
            timing={
                "generated_at_sync_ns": self._component.now_ns(),
                "valid_for_ns": int(DEADLINE_MS * 1_000_000),
                "late_policy": "reject",
            },
        )
        if not response_ok(response):
            return False
        self._player.accept(request, extract_payload(response))
        return True
