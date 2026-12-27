"""``run_subsystem`` ends in an orderly way when Control stops a managed program."""
from __future__ import annotations

import signal
import subprocess
import sys
import unittest
from pathlib import Path


TUTORIALS = Path(__file__).resolve().parents[1]

PROGRAM = """
import signal, sys, time
signal.signal(signal.SIGINT, signal.default_int_handler)  # A background job of a shell ignores Ctrl+C.
sys.path[:0] = sys.argv[1:]
from runtime import run_subsystem

class Program:
    name = "program"
    state = "Operating"
    def initialize(self): pass
    def start(self): print("started", flush=True); time.sleep(0.2)
    def terminate(self): print("stopping", flush=True); time.sleep(float(PAUSE)); print("terminated", flush=True)

run_subsystem(Program())
"""


class RunSubsystemTest(unittest.TestCase):
    def start(self, pause: str) -> subprocess.Popen:
        paths = [str(TUTORIALS / "support" / "python"), str(TUTORIALS / "lib")]
        process = subprocess.Popen([sys.executable, "-c", PROGRAM.replace("PAUSE", pause), *paths],
                                   stdout=subprocess.PIPE, text=True)
        self.addCleanup(process.stdout.close)
        self.addCleanup(process.wait)
        self.addCleanup(process.kill)
        self.assertEqual(process.stdout.readline(), "started\n")
        return process

    def test_sigterm_and_ctrl_c_run_the_termination(self) -> None:
        # Without this, a managed stop skipped on_terminate: the App left its task and its drive session open.
        for number in (signal.SIGTERM, signal.SIGINT):
            with self.subTest(signal=number.name):
                process = self.start("0")
                process.send_signal(number)
                self.assertEqual(process.communicate(timeout=10)[0], "stopping\nterminated\n")
                self.assertEqual(process.returncode, 0)

    def test_a_second_sigterm_ends_a_program_that_hangs(self) -> None:
        process = self.start("60")
        process.terminate()
        self.assertEqual(process.stdout.readline(), "stopping\n")
        process.terminate()
        self.assertEqual(process.wait(timeout=10), -signal.SIGTERM)


if __name__ == "__main__":
    unittest.main()
