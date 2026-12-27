"""Whether a request may still run a handler. terminate() ends that."""

from __future__ import annotations

import threading
from contextlib import contextmanager
from typing import Iterator


class HandlerAdmission:
    """Refuses requests once closed, and counts the Control and Procedure handlers that run.

    A request is either refused or counted, never both. So when close() and
    wait_idle() have returned, no handler can write a command any more, except
    one that is still running after the timeout.
    """

    def __init__(self) -> None:
        # Its lock is re-entrant: a signal handler may call terminate() on this thread.
        self._condition = threading.Condition()
        self._open = True
        self._running = 0
        self._here = threading.local()

    @property
    def is_open(self) -> bool:
        return self._open

    def open(self) -> None:
        with self._condition:
            self._open = True

    def close(self) -> None:
        with self._condition:
            self._open = False

    @contextmanager
    def handler(self) -> Iterator[bool]:
        """True while the request may run its handler, False when it must be refused."""
        with self._condition:
            admitted = self._open
            if admitted:
                self._running += 1
        if not admitted:
            yield False
            return
        self._here.running = self._running_here() + 1
        try:
            yield True
        finally:
            self._here.running -= 1
            with self._condition:
                self._running -= 1
                self._condition.notify_all()

    def wait_idle(self, timeout_s: float) -> bool:
        """Wait for the running handlers, except for one that called this itself."""
        own = self._running_here()
        with self._condition:
            return self._condition.wait_for(lambda: self._running <= own, timeout=timeout_s)

    def _running_here(self) -> int:
        return getattr(self._here, "running", 0)
