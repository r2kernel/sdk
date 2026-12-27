from __future__ import annotations

import signal
import socket
import subprocess
import sys
import time
import unittest
from pathlib import Path

SCRIPT = Path(__file__).resolve().parents[1] / "run_sim_world.py"


def free_port() -> int:
    with socket.socket() as probe:
        probe.bind(("127.0.0.1", 0))
        return probe.getsockname()[1]


def listens(port: int) -> bool:
    with socket.socket() as probe:
        probe.settimeout(0.5)
        return probe.connect_ex(("127.0.0.1", port)) == 0


def wait_for(condition, seconds: float = 10.0) -> bool:
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        if condition():
            return True
        time.sleep(0.05)
    return False


class RunSimWorldTests(unittest.TestCase):
    def test_both_programs_end_with_the_world(self) -> None:
        for number in (signal.SIGTERM, signal.SIGINT):
            with self.subTest(signal=number):
                ports = [free_port(), free_port()]
                world = subprocess.Popen(
                    [sys.executable, str(SCRIPT), "--simulator-port", str(ports[0]), "--frontend-port", str(ports[1])],
                    stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                )
                try:
                    self.assertTrue(wait_for(lambda: all(map(listens, ports))), "the world did not start")
                    world.send_signal(number)
                    self.assertEqual(world.wait(timeout=10), 0)
                    self.assertTrue(wait_for(lambda: not any(map(listens, ports))), "a program kept its port")
                finally:
                    world.kill()


if __name__ == "__main__":
    unittest.main()
