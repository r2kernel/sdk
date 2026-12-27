from __future__ import annotations

import argparse
import os
import sys
import threading
from pathlib import Path


def _tutorial_root() -> Path:
    current = Path(__file__).resolve()
    for parent in current.parents:
        if (parent / "subsystems").is_dir() and (parent / "simulator").is_dir():
            return parent
    candidates = [
        os.environ.get("R2KERNEL_TUTORIAL_ROOT"),
        str(Path(os.environ.get("R2KERNEL_HOME", "/opt/r2kernel")) / "tutorials"),
        "/opt/r2kernel/tutorials",
    ]
    for candidate in candidates:
        if not candidate:
            continue
        root = Path(candidate)
        if (root / "subsystems").is_dir() and (root / "simulator").is_dir():
            return root
    raise RuntimeError(
        "could not locate R2Kernel tutorial runtime; set R2KERNEL_TUTORIAL_ROOT or install tutorials under /opt/r2kernel/tutorials"
    )


_ROOT = _tutorial_root()
_SUPPORT_PY = _ROOT / "support" / "python"
if str(_SUPPORT_PY) not in sys.path:
    sys.path.insert(0, str(_SUPPORT_PY))

sys.path.insert(0, str(_ROOT / "lib"))
sys.path.insert(0, str(Path(__file__).resolve().parent))

from runtime import (  # noqa: E402
    default_manifest_path, default_user_data_path, ensure_control_running,
    format_python_import_error, run_subsystem, wait_for_control_ready,
)

try:
    from r2kernel import ComponentSubsystem
    from r2kernel.platform import PlatformExecutor
except ModuleNotFoundError as exc:
    raise SystemExit(format_python_import_error(exc.name))

from cleaner_contract import DISPOSE, PLATFORM_ID, load_settings, simulation_grants  # noqa: E402
from common import WORLD_EVENT_SIZE  # noqa: E402
from providers import CleanerProvider  # noqa: E402
from standard_types import POSE_ESTIMATE  # noqa: E402


# Control ends a managed program 3 s after its stop request. The whole stop has to fit in there.
STOP_TIMEOUT_S = 1.5


class CleanerExecutorSubsystem(ComponentSubsystem):
    """Own the simulation ledger, provider bindings and exclusive drive lease."""

    def __init__(self, *, name="component.cleaner_executor", log_level="INFO",
                 user_data_path=None, manifest_path=None, deployment_manifest_path=None):
        data = user_data_path or default_user_data_path(__file__, "cleaner_executor")
        super().__init__(
            name=name, log_level=log_level, user_data_path=data,
            manifest_path=manifest_path or default_manifest_path(__file__, "cleaner_executor"),
            deployment_manifest_path=deployment_manifest_path,
        )
        self._ledger_path = Path(data).resolve() / "platform.sqlite"
        self._settings = load_settings()
        self._executor: PlatformExecutor | None = None
        self._stop_worker = threading.Event()
        self._stopping, self._stopped = threading.Event(), threading.Event()
        self._worker: threading.Thread | None = None

    def on_initialize(self) -> bool:
        if self._executor:
            self.on_terminate()
        provider = CleanerProvider(self, drive_validity_ms=self._settings["drive_validity_ms"],
                                   scan_range_m=self._settings["scan_range_m"])
        self.register_event_subscribe(topic="pose_estimate", type=POSE_ESTIMATE, size=WORLD_EVENT_SIZE,
                                      callback=provider.on_pose)
        executor = PlatformExecutor(
            self.subsystem_manifest.path.parent / "catalog.yaml",
            {"cleaner": provider}, self._ledger_path, platform_id=PLATFORM_ID,
            grants=simulation_grants(self.subsystem_manifest.platform_catalog),
            clock=self.now_ns, approve=self._approve_simulated_action,
        )
        try:
            executor.register(self)
        except Exception:
            executor.close()
            raise
        self._executor = executor
        return True

    def _approve_simulated_action(self, owner, action, request_key, payload):
        # Explicit simulation policy for the irreversible disposal task.
        return action != DISPOSE or self._settings["allow_simulated_disposal"]

    def _run(self) -> None:
        period = self._settings["executor_period_ms"] / 1000
        problem = None
        while not self._stop_worker.wait(period):
            try:
                if not self._stopping.is_set():
                    self._executor.tick()
                elif self._executor.cancel_tasks_and_sessions():
                    self._stopped.set()
                problem = None
            except Exception as exc:
                # Every device had its turn, for example while the ledger cannot be written. Keep
                # ticking, because tick() also repeats a stop that a device has not confirmed.
                if repr(exc) != problem:
                    problem = repr(exc)
                    self.logger.error("Platform", f"Executor tick failed: {problem}")

    def on_start(self) -> bool:
        self.start_event_transport()
        self.start_procedure_server()
        self._stop_worker.clear()
        self._worker = threading.Thread(target=self._run, name=f"{self.name}-tasks", daemon=True)
        self._worker.start()
        return True

    def _end_work(self) -> bool:
        """Let the worker repeat the stop for a limited time, also when a device blocks a call."""
        if self._worker is None:
            return self._executor is None or self._executor.cancel_tasks_and_sessions()
        self._stopped.clear()
        self._stopping.set()
        try:
            return self._stopped.wait(STOP_TIMEOUT_S)
        finally:
            self._stopping.clear()

    def _end_worker(self, timeout_s: float | None = None) -> None:
        self._stop_worker.set()
        if self._worker is not None:
            self._worker.join(timeout_s)
            self._worker = None

    def on_stop(self) -> bool:
        self.stop_procedure_server()
        if not self._end_work():
            # The worker keeps running, because its ticks repeat the stop and handle an operator's
            # release. The error makes the state Faulted. Stop or Reset can try again.
            raise RuntimeError("A device has not confirmed its stop, see `r2kernel subsystem reservations`")
        self._end_worker()
        return True

    on_resume = on_start
    on_pause = on_stop
    on_reset = on_stop

    def on_terminate(self) -> bool:
        try:
            self.on_stop()
            executor, self._executor = self._executor, None
            if executor:
                executor.close()
        finally:
            # After an unconfirmed stop there is no time for another step or for a silent device.
            # The ledger needs no close. It keeps the task, and the next start stops the device.
            self._end_worker(0.5)
            self.stop_event_transport()
        return True


def main() -> int:
    parser = argparse.ArgumentParser(description="Run the robot cleaner platform executor.")
    parser.add_argument("--name", default="component.cleaner_executor", help="Subsystem name.")
    parser.add_argument("--log-level", default="INFO", help="Logger level.")
    parser.add_argument("--manifest", default=None, help="Path to this subsystem manifest.")
    parser.add_argument("--deployment-manifest", default=None, help="Path to the deployment binding manifest.")
    parser.add_argument("--user-data-path", default=None, help="Path to userdata directory.")
    args = parser.parse_args()
    os.environ.setdefault("R2KERNEL_CONTRACT_SPEC_ROOTS", str(Path(__file__).resolve().parent / "spec"))

    ensure_control_running()
    wait_for_control_ready()
    run_subsystem(
        CleanerExecutorSubsystem(
            name=args.name,
            log_level=args.log_level,
            user_data_path=args.user_data_path,
            manifest_path=args.manifest,
            deployment_manifest_path=args.deployment_manifest,
        )
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
