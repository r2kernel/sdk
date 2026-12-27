"""The simulated sound device of the robot. It keeps what was played last, and browsers fetch it from here."""

from __future__ import annotations

import base64
import binascii
import threading
from collections import deque
from typing import Any

from speaker_playback import SPEAKER_FORMAT, frame_bytes


class SoundOutput:
    """Recent audio of one simulator run. Each browser has its own cursor."""

    def __init__(self, session_id: str, *, history_s: float = 2.0) -> None:
        self._session_id = session_id
        self._size = frame_bytes(SPEAKER_FORMAT)
        self._history_frames = int(history_s * SPEAKER_FORMAT["sample_rate_hz"])
        self._pieces: deque[tuple[int, bytes]] = deque()  # first frame index, audio
        self._end = 0
        self._lock = threading.Lock()

    def play(self, params: dict[str, Any] | None) -> dict[str, Any]:
        """Take audio from the gateway."""
        params = params or {}
        if params.get("format") != SPEAKER_FORMAT:
            raise ValueError(f"the sound device takes only {SPEAKER_FORMAT}")
        try:
            payload = base64.b64decode(params.get("payload") or "", validate=True)
        except (TypeError, binascii.Error) as exc:
            raise ValueError("payload must be base64 text") from exc
        if not payload or len(payload) % self._size:
            raise ValueError("payload must have whole audio frames")
        with self._lock:
            self._pieces.append((self._end, payload))
            self._end += len(payload) // self._size
            while len(self._pieces) > 1 and self._end - self._pieces[1][0] >= self._history_frames:
                self._pieces.popleft()
            return {"ok": True, "played_frames": self._end}

    def read(self, session_id: str | None = None, next_frame_index: int | None = None) -> dict[str, Any]:
        """Return the audio from ``next_frame_index`` on.

        A new listener, or one of an earlier simulator run, starts at the end and
        never hears what was played before.
        """
        with self._lock:
            first = self._end
            if session_id == self._session_id and next_frame_index is not None and 0 <= next_frame_index < self._end:
                first = max(next_frame_index, self._pieces[0][0])
            audio = b"".join(
                payload[max(0, first - start) * self._size :]
                for start, payload in self._pieces
                if start + len(payload) // self._size > first
            )
            return {
                "session_id": self._session_id,
                "sample_rate_hz": SPEAKER_FORMAT["sample_rate_hz"],
                "first_frame_index": first,
                "frame_count": len(audio) // self._size,
                "payload": base64.b64encode(audio).decode("ascii"),
            }
