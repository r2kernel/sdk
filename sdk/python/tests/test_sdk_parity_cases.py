"""Cases shared with the C++ SDK tests (sdk/testdata/parity).

The C++ SDK runs the same files from tests/control_local_policy_test.cpp and
tests/sdk_parity_cases_test.cpp; both SDKs must reach the same decisions.
"""

from __future__ import annotations

import json
import os
import stat
import threading
from pathlib import Path
from types import SimpleNamespace
from typing import Any
from unittest.mock import patch

import pytest

from sdk_parity_support import PARITY_DIR, deployment_case, parity_cases, write_case_files

if not PARITY_DIR.is_dir():
    pytest.skip(f"shared SDK parity cases are not available: {PARITY_DIR}", allow_module_level=True)

from r2kernel.core.native_control import NativeControlClient  # noqa: E402
from r2kernel.helper.logger import Logger  # noqa: E402
from r2kernel.manifest import (  # noqa: E402
    BindingReference,
    ManifestError,
    load_application_manifest,
    load_deployment_manifest,
    load_robot_platform_manifest,
    load_subsystem_manifest,
)
from r2kernel.wrapper.subsystem import Subsystem  # noqa: E402
from test_transport_authority import _runtime  # noqa: E402


def _ids(cases: list[dict[str, Any]]) -> list[str]:
    return [case["name"] for case in cases]


SOCKET_MODE_CASES = parity_cases("ipc-socket-mode.yaml")
HOST_AUTHORITY_CASES = parity_cases("host-authority.yaml")
VALIDATION_CASES = parity_cases("manifest-validation.yaml") + parity_cases("deployment-validation.yaml")
SEARCH_CASES = parity_cases("manifest-search.yaml")
USER_DATA_CASES = parity_cases("user-data-folder.yaml")
LOADERS = {
    "subsystem": load_subsystem_manifest,
    "robot": load_robot_platform_manifest,
    "application": load_application_manifest,
    "deployment": load_deployment_manifest,
}


@pytest.mark.parametrize("case", SOCKET_MODE_CASES, ids=_ids(SOCKET_MODE_CASES))
def test_control_handler_socket_mode(case: dict[str, Any], tmp_path: Path) -> None:
    path = tmp_path / "handler.sock"
    path.write_text("", encoding="utf-8")
    path.chmod(0o600)
    environment = {"R2KERNEL_RUNTIME_IPC_GROUP": "r2kernel-parity-absent-group"}
    if case["env"] is not None:
        environment["R2KERNEL_RUNTIME_IPC_SOCKET_MODE"] = case["env"]
    client = object.__new__(NativeControlClient)
    with patch.dict(os.environ, environment):
        if case["env"] is None:
            os.environ.pop("R2KERNEL_RUNTIME_IPC_SOCKET_MODE", None)
        if "error" in case:
            with pytest.raises(ValueError) as refused:
                client._apply_local_ipc_socket_policy(str(path))
            assert case["error"] in str(refused.value)
            return
        client._apply_local_ipc_socket_policy(str(path))
    assert f"{stat.S_IMODE(path.stat().st_mode):04o}" == case["mode"]


@pytest.mark.parametrize("case", HOST_AUTHORITY_CASES, ids=_ids(HOST_AUTHORITY_CASES))
def test_protocol_host_authority(case: dict[str, Any]) -> None:
    runtime = _runtime()
    observed: list[tuple[Any, str]] = []

    def handler(request: dict[str, Any]) -> dict[str, Any]:
        observed.append((runtime.current_protocol_host_authority(), request["sender"]))
        return {"ts": 1, "status": 0, "payload": b""}

    runtime._control_handler = handler
    request = {"topic": "anything", "ts": 1, "payload": b"", "sender": case["sender"],
               "_manager_peer_verified": case["verified"]}
    if "error" in case:
        with pytest.raises(ValueError) as refused:
            runtime._dispatch_control_request(request)
        assert case["error"] in str(refused.value)
        assert observed == []
    else:
        runtime._dispatch_control_request(request)
        assert observed == [(case["authority"], case["handler_sender"])]
    assert runtime.current_protocol_host_authority() is None


PROVIDER_TOPICS = ("procedure.call", "procedure.call_typed/work", "procedure.call_typed/work timed",
                   "operation.start", "operation.start_typed/work", "operation.start_typed/work timed")
CALLER_CASES = [case for case in HOST_AUTHORITY_CASES if "error" not in case]


@pytest.mark.parametrize("topic", PROVIDER_TOPICS)
@pytest.mark.parametrize("case", CALLER_CASES, ids=_ids(CALLER_CASES))
def test_procedure_and_operation_handlers_learn_the_caller(case: dict[str, Any], topic: str) -> None:
    runtime = _runtime()
    runtime._operation_lock = threading.RLock()
    runtime._operation_quiescence = threading.Condition(runtime._operation_lock)
    runtime._operation_records = {}
    runtime._operation_server_enabled = True
    runtime._publish_operation_state = runtime._publish_operation_result = lambda **_kwargs: None
    accepted: list[str] = []
    runtime._concurrent_operations = set()
    runtime._submit_operation = accepted.append
    contract = {"request_type": "Request", "response_type": "Response", "result_type": "Response",
                "timing_support": "optional"}
    runtime._procedure_contracts = runtime._operation_contracts = {"work": contract}
    timing = {"request_id_u64": 7, "generated_at_sync_ns": 1, "sent_at_sync_ns": 1, "execute_at_sync_ns": 1,
              "priority": 1, "late_policy": "drop"}
    runtime._get_rust_message_codec = lambda: SimpleNamespace(
        decode_message=lambda _reference, payload: {}, encode_message=lambda _reference, _value: b"",
        decode_control_request_wire=lambda payload: (timing, payload))
    observed: list[tuple[Any, ...]] = []

    def handler(_params: dict[str, Any], context: Any) -> dict[str, Any]:
        observed.append((context.source_subsystem_name, context.host_authority, runtime.current_protocol_host_authority(),
                         runtime.current_control_source_authority()))
        return {}

    runtime._procedure_handlers["work"] = runtime._operation_handlers["work"] = handler
    topic, _, timed = topic.partition(" ")
    message = {"procedure": "work", "operation": "work", "request_id": "r", "params": {}}
    request = {"topic": topic, "ts": 1, "payload": b"" if "typed" in topic else json.dumps(message).encode(),
               "sender": case["sender"], "_manager_peer_verified": case["verified"]}
    with patch("r2kernel.core._runtime_dispatch._is_control_wire", lambda _payload: bool(timed)):
        reply = runtime._dispatch_control_request(request)
    assert reply["status"] == 0, reply
    # An Operation runs later and on another thread.
    for operation_id in accepted:
        worker = threading.Thread(target=runtime._run_operation, args=(operation_id,))
        worker.start()
        worker.join(5)
    assert len(accepted) == topic.startswith("operation")
    assert observed == [(case["handler_sender"], case["authority"], case["authority"], None)]


@pytest.mark.parametrize("case", VALIDATION_CASES, ids=_ids(VALIDATION_CASES))
def test_manifest_validation(case: dict[str, Any], tmp_path: Path) -> None:
    path = write_case_files(case, tmp_path)
    load = LOADERS[case["load"]]
    if case["expect"] == "accept":
        load(path)
        return
    with pytest.raises(ManifestError) as refused:
        load(path)
    assert case["error"] in str(refused.value)


class _SearchProbe(Subsystem):
    def on_initialize(self) -> bool:
        return True

    def on_start(self) -> bool:
        return True

    def on_terminate(self) -> bool:
        return True

    def on_reset(self) -> bool:
        return True


class _OfflineRuntime:
    def __init__(self, **_kwargs: Any) -> None:
        pass


WARNING_CASES = [case for case in VALIDATION_CASES if "warnings" in case]


@pytest.mark.parametrize("case", WARNING_CASES, ids=_ids(WARNING_CASES))
def test_unresolved_interfaces_are_logged_once(case: dict[str, Any], tmp_path: Path) -> None:
    deployment = write_case_files(case, tmp_path)
    manifest = tmp_path / "probe.yaml"
    manifest.write_text("kind: r2kernel.subsystem\nversion: 1\nsubsystem: {name: probe, role: component}\n", encoding="utf-8")
    logged: list[str] = []
    with (
        patch("r2kernel.wrapper.subsystem.SubsystemRuntime", _OfflineRuntime),
        patch.object(Logger, "warning", lambda _self, _tag, message, *_args: logged.append(message)),
    ):
        _SearchProbe(
            name="probe",
            user_data_path=str(tmp_path / "userdata"),
            manifest_path=manifest,
            deployment_manifest_path=deployment,
        )
    assert logged == case["warnings"]


def test_an_unresolved_interface_cannot_be_bound_later(tmp_path: Path) -> None:
    deployment = load_deployment_manifest(
        deployment_case("deployment_unknown_provided_contract_not_connected", tmp_path)
    )
    localizer = deployment.subsystems["component.localizer"]
    assert localizer.provides["map_state"].visibility == "unresolved"
    assert localizer.declared_apis == ("api.perception.query.v1",)
    with pytest.raises(ManifestError, match="provides.map_state uses unknown public contract"):
        deployment.resolve(
            "app.pick_place", "objects", target_override=BindingReference("component.localizer", "map_state")
        )


@pytest.mark.parametrize("case", SEARCH_CASES, ids=_ids(SEARCH_CASES))
def test_manifest_search_order(case: dict[str, Any], tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    root = tmp_path.resolve()
    for relative in case["files"]:
        path = root / relative
        path.parent.mkdir(parents=True, exist_ok=True)
        if relative.endswith("subsystem.yaml"):
            path.write_text(
                "kind: r2kernel.subsystem\nversion: 1\nsubsystem: {name: probe, role: component}\n", encoding="utf-8"
            )
        else:
            path.write_text("kind: r2kernel.deployment\nversion: 1\nsubsystems: {}\n", encoding="utf-8")
    (root / case["cwd"]).mkdir(parents=True, exist_ok=True)
    monkeypatch.chdir(root / case["cwd"])
    monkeypatch.setenv("HOME", str(root / "home"))
    for variable in ("R2KERNEL_SUBSYSTEM_MANIFEST", "R2KERNEL_DEPLOYMENT_MANIFEST", "R2KERNEL_BINDINGS"):
        monkeypatch.delenv(variable, raising=False)
    for variable, value in (case.get("env") or {}).items():
        monkeypatch.setenv(variable, value.replace("<root>", str(root)))
    user_data = case["user_data"]
    options: dict[str, Any] = {"user_data_path": user_data if user_data.startswith("./") else str(root / user_data)}
    for option in ("manifest_path", "deployment_manifest_path"):
        if case.get(option):
            options[option] = case[option].replace("<root>", str(root))
    with patch("r2kernel.wrapper.subsystem.SubsystemRuntime", _OfflineRuntime):
        if case.get("error"):
            with pytest.raises(RuntimeError) as refused:
                _SearchProbe(name="probe", **options)
            assert case["error"] in str(refused.value)
            return
        subsystem = _SearchProbe(name="probe", **options)
    assert subsystem.subsystem_manifest.path == root / case["subsystem_manifest"]
    deployment = subsystem.deployment_manifest
    if case.get("deployment_manifest"):
        assert deployment is not None and deployment.path == root / case["deployment_manifest"]
    else:
        assert deployment is None


@pytest.mark.parametrize("case", USER_DATA_CASES, ids=_ids(USER_DATA_CASES))
def test_user_data_folder(case: dict[str, Any], tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    root = tmp_path.resolve()
    files = {"work/subsystem.yaml": "kind: r2kernel.subsystem\nversion: 1\nsubsystem: {name: probe, role: component}\n",
             **case.get("files", {})}
    for relative, text in files.items():
        (root / relative).parent.mkdir(parents=True, exist_ok=True)
        (root / relative).write_text(text, encoding="utf-8")
    monkeypatch.chdir(root / "work")
    for variable in ("R2KERNEL_SUBSYSTEM_MANIFEST", "R2KERNEL_DEPLOYMENT_MANIFEST", "R2KERNEL_BINDINGS",
                     "R2KERNEL_PACKAGE_RUNTIME_DIR"):
        monkeypatch.delenv(variable, raising=False)
    if "runtime_dir" in case:
        monkeypatch.setenv("R2KERNEL_PACKAGE_RUNTIME_DIR", case["runtime_dir"].replace("<root>", str(root)))
    options = {"user_data_path": case["user_data"].replace("<root>", str(root))} if "user_data" in case else {}
    config = root / case["folder"] / "config"
    with patch("r2kernel.wrapper.subsystem.SubsystemRuntime", _OfflineRuntime):
        subsystem = _SearchProbe(name="probe", **options)
        assert subsystem.config_data == case["settings"]
        assert config.exists() == case["is_created"]
        assert (config.parent / "log").is_dir()
        assert subsystem.config_reload() == case["settings"]
        subsystem.config_set(1, "saved", save=True)
        assert _SearchProbe(name="probe", **options).config_data == {**case["settings"], "saved": 1}
    for relative, text in files.items():
        if root / relative != config:
            assert (root / relative).read_text(encoding="utf-8") == text
    assert {path.parent for path in root.rglob("config")} == {config.parent} | {
        (root / relative).parent for relative in case.get("files", {})}
