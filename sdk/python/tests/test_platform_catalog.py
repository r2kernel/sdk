"""Catalog validation, deployment binding resolution and native codec preparation."""
from __future__ import annotations

from pathlib import Path
from tempfile import TemporaryDirectory
from types import SimpleNamespace
import unittest

import yaml

from r2kernel.contract import ContractSpecError, load_api_contract_spec, validate_package_spec_roots
from r2kernel.contract.action import action_message_refs
from r2kernel.core.codec_lifecycle import CodecLifecycle
from r2kernel.manifest import ManifestError, load_deployment_manifest, load_subsystem_manifest
from r2kernel.manifest.loader import _unresolved_interface_warnings
from r2kernel.platform import PlatformClient, PlatformError
from r2kernel.platform.catalog import load_action, load_catalog
from r2kernel.spec_paths import resolve_spec_path


TRANSFER = "action.material.transfer.v1"
PRESENCE = "action.cell.workpiece_presence.v1"
MODE = "action.cell.mode.v1"
UNAVAILABLE = "action.vendor.unknown.v1"
ENTRY = {"id": TRANSFER, "provider": "arm", "resources": ["arm", "zone"]}


def write(path, data):
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(yaml.safe_dump(data), encoding="utf-8")
    return path


def subsystem(name, **fields):
    return {
        "version": 1, "kind": "r2kernel.subsystem",
        "subsystem": {"name": name, "role": name.split(".")[0]}, **fields,
    }


def lifecycle_for(manifest):
    return CodecLifecycle(SimpleNamespace(
        _owner=SimpleNamespace(_subsystem_manifest=manifest),
        _event=SimpleNamespace(_message_codec=None),
        _control_dispatch_running=False, _control_target_cache={},
        _control_contracts={}, _procedure_contracts={}, _operation_contracts={},
        get_publish_info=lambda: (), get_subscribe_info=lambda: (),
    ))


class PlatformCatalogTests(unittest.TestCase):
    def setUp(self):
        directory = TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)
        self.catalog = self.root / "executor" / "catalog.yaml"
        self.write_catalog([ENTRY])
        write(self.catalog.with_name("subsystem.yaml"), subsystem(
            "component.executor", provides={"facade": "component.platform_executor.v1"},
            platform={"catalog": "catalog.yaml"},
        ))
        self.app = self.root / "app" / "subsystem.yaml"
        self.write_app({"required": [TRANSFER], "optional": [MODE, UNAVAILABLE]})
        write(self.root / "cell" / "subsystem.yaml", subsystem(
            "compound.abstract", requires={"executor": "component.platform_executor.v1"},
            exports={"public": {"contract": "api.platform.v1", "from": {"requirement": "executor"}}},
        ))
        self.deployment = write(self.root / "deployment.yaml", {
            "kind": "r2kernel.deployment", "version": 1,
            "instances": {
                "app.production": {"manifest": "app/subsystem.yaml", "launch": "external"},
                "compound.cell": {"manifest": "cell/subsystem.yaml", "launch": "external"},
                "component.robot": {"manifest": "executor/subsystem.yaml", "launch": "external"},
            },
            "bindings": {
                "app.production.platform": "compound.cell.public",
                "compound.cell.executor": {"to": "component.robot.facade"},
            },
        })

    def write_catalog(self, entries):
        write(self.catalog, {"version": 1, "kind": "platform_catalog", "entries": entries})

    def write_app(self, actions, **fields):
        write(self.app, subsystem("app.test", requires={
            "platform": {"contract": "api.platform.v1", "actions": actions, **fields},
        }))

    def test_public_surface_and_provider_replacement(self):
        platform = load_api_contract_spec("api.platform.v1")
        self.assertEqual(len(platform.procedures), 11)
        self.assertFalse(platform.controls)
        self.assertFalse(platform.operations)
        self.assertFalse(platform.events)
        first = load_deployment_manifest(self.deployment)
        bound = first.resolve("app.production", "platform")
        self.assertEqual(bound.target_subsystem, "component.robot")
        self.assertEqual(bound.provider_interface, "facade")
        first_app = first.subsystems["app.production"]
        self.assertIn(MODE, first_app.action_hashes)
        self.assertNotIn(UNAVAILABLE, first_app.action_hashes)
        self.write_catalog([dict(ENTRY, provider="belt", resources=["conveyor", "zone"]),
                            {"id": PRESENCE, "provider": "sensor", "resources": []}])
        second = load_deployment_manifest(self.deployment)
        provider = second.subsystems["component.robot"]
        self.assertEqual(provider.platform_catalog[TRANSFER]["provider"], "belt")
        self.assertEqual(first_app.action_hashes[TRANSFER], provider.action_hashes[TRANSFER])
        self.assertNotIn(PRESENCE, first_app.action_hashes)

    def test_bound_provider_missing_required_action_is_rejected(self):
        self.write_catalog([dict(ENTRY, id=MODE)])
        with self.assertRaisesRegex(ManifestError, "lacks required Action " + TRANSFER):
            load_deployment_manifest(self.deployment)

    def test_an_unknown_action_matters_only_to_a_binding_that_requires_it(self):
        def load(required, entries=(ENTRY, dict(ENTRY, id=UNAVAILABLE)), bound=True):
            self.write_catalog(list(entries))
            self.write_app({"required": required}, required=bound)
            document = yaml.safe_load(self.deployment.read_text())
            document["bindings"].pop("app.production.platform", None)
            if bound:
                document["bindings"]["app.production.platform"] = "compound.cell.public"
            write(self.deployment, document)
            return load_deployment_manifest(self.deployment)

        def warning(name):
            return f"Deployment subsystem {name}: this process does not know Action {UNAVAILABLE!r}, so it is ignored"

        manifest = load([TRANSFER])
        provider = manifest.subsystems["component.robot"]
        self.assertEqual((list(provider.platform_catalog), provider.unresolved_actions), ([TRANSFER], (UNAVAILABLE,)))
        self.assertEqual(_unresolved_interface_warnings(manifest), (warning("component.robot"),))
        # An App that nothing binds.
        manifest = load([TRANSFER, UNAVAILABLE], entries=[ENTRY], bound=False)
        self.assertEqual(_unresolved_interface_warnings(manifest), (warning("app.production"),))
        with self.assertRaisesRegex(ManifestError, "app.production.platform: this process does not know required "
                                                   f"Action {UNAVAILABLE} of app.production"):
            load([TRANSFER, UNAVAILABLE])
        # The subsystem itself needs the document of each of its Actions.
        for path in (self.app, self.catalog.with_name("subsystem.yaml")):
            with self.assertRaisesRegex(ManifestError, UNAVAILABLE):
                self.write_catalog([ENTRY, dict(ENTRY, id=UNAVAILABLE)])
                load_subsystem_manifest(path)
        # Neither a repeated entry nor a broken document counts as unknown.
        with self.assertRaisesRegex(ManifestError, "duplicate Action"):
            load([TRANSFER], entries=[ENTRY, dict(ENTRY, id=UNAVAILABLE), dict(ENTRY, id=UNAVAILABLE)])
        write(self.catalog.with_name("package.yaml"), {
            "schema_version": 1, "name": "vendor.executor", "contracts": {"spec_roots": ["spec"]},
            "entrypoint": {"command": "run.py"}})
        write(self.catalog.parent / "spec/actions/action/vendor/unknown/v1.yaml", {"kind": "action"})
        with self.assertRaisesRegex(ManifestError, UNAVAILABLE):
            load([TRANSFER])

    def test_catalog_is_local_and_mandatory(self):
        provider = self.catalog.with_name("subsystem.yaml")
        self.catalog.unlink()
        with self.assertRaisesRegex(ManifestError, "platform.catalog"):
            load_subsystem_manifest(provider)
        self.catalog.symlink_to(self.app)
        with self.assertRaisesRegex(ManifestError, "within the manifest directory"):
            load_subsystem_manifest(provider)

    def test_each_binding_selects_its_own_actions(self):
        write(self.app, subsystem("app.test", requires={
            "platform": {"contract": "api.platform.v1", "actions": {"required": [TRANSFER]}},
            "second": {"contract": "api.platform.v1", "required": False,
                       "actions": {"required": [MODE], "optional": [TRANSFER]}},
            "empty": {"contract": "api.platform.v1", "required": False, "actions": {}},
        }))
        app = load_deployment_manifest(self.deployment).subsystems["app.production"]
        self.assertTrue(app.requires["platform"].required)
        self.assertFalse(app.requires["second"].required)
        self.assertEqual(app.action_requirements, {
            "platform": {"required": (TRANSFER,), "optional": ()},
            "second": {"required": (MODE,), "optional": (TRANSFER,)},
            "empty": {"required": (), "optional": ()},
        })
        self.write_app({"required": [UNAVAILABLE]}, required=False)
        with self.assertRaisesRegex(ManifestError, "unknown Action"):
            load_subsystem_manifest(self.app)

    def test_client_uses_only_the_selected_manifest_requirement(self):
        from unittest.mock import patch

        manifest = load_subsystem_manifest(self.app)
        subsystem = SimpleNamespace(subsystem_manifest=manifest, now_ns=lambda: 0)
        options = dict(platform_id="cell", key_id="key", secret=b"k" * 32)
        with self.assertRaisesRegex(PlatformError, "contract_mismatch"):
            PlatformClient.from_subsystem(subsystem, "unknown", **options)
        with self.assertRaisesRegex(PlatformError, "contract_mismatch"):
            PlatformClient.from_subsystem(SimpleNamespace(), "platform", **options)
        with patch.object(PlatformClient, "_pages", return_value=[]):
            with self.assertRaisesRegex(PlatformError, "missing_required"):
                PlatformClient.from_subsystem(subsystem, "platform", **options)
            self.write_app({})
            subsystem.subsystem_manifest = load_subsystem_manifest(self.app)
            client = PlatformClient.from_subsystem(subsystem, "platform", **options)
            self.assertEqual(client.describe_catalog(), {})
            with self.assertRaisesRegex(PlatformError, "unsupported"):
                client.submit_task(TRANSFER, {}, request_key="blocked")

    def test_actions_must_only_appear_on_app_platform_requirements(self):
        declaration = {"contract": "api.platform.v1", "actions": {}}
        for document in (
            subsystem("app.test", requires={"platform": "api.platform.v1"}),
            subsystem("app.test", requires={"platform": {"contract": "api.platform.v1"}}),
            subsystem("app.test", requires={"other": {"contract": "api.locomotion.velocity.v1", "actions": {}}}),
            subsystem("component.test", requires={"platform": declaration}),
            subsystem("component.test", provides={"platform": declaration}),
            subsystem("compound.test", requires={"executor": "component.platform_executor.v1"},
                      exports={"platform": dict(declaration, source={"requirement": "executor"})}),
        ):
            with self.subTest(document=document), self.assertRaisesRegex(ManifestError, "actions|only an App"):
                load_subsystem_manifest(write(self.app, document))

    def test_repeated_inline_action_keys_are_rejected_and_aliases_still_work(self):
        base = yaml.safe_dump(subsystem("app.test"))
        self.app.write_text(base + """
requires:
  platform:
    contract: api.platform.v1
    actions:
      required: [action.cell.mode.v1]
      required: []
""")
        with self.assertRaisesRegex(ManifestError, "Duplicate manifest key 'required'"):
            load_subsystem_manifest(self.app)
        self.app.write_text(base + """
defaults: &defaults
  required: [action.cell.mode.v1]
requires:
  platform:
    contract: api.platform.v1
    actions:
      <<: *defaults
      optional: [action.material.transfer.v1]
""")
        app = load_subsystem_manifest(self.app)
        self.assertEqual(app.action_requirements["platform"], {"required": (MODE,), "optional": (TRANSFER,)})

    def test_invalid_or_ambiguous_configuration(self):
        for entries in ([ENTRY, ENTRY], [dict(ENTRY, provider=123)], [dict(ENTRY, resources=[])],
                        [dict(ENTRY, typo=123)], [dict(ENTRY, resources=["arm", "arm"])]):
            with self.subTest(entries=entries), self.assertRaises(ContractSpecError):
                self.write_catalog(entries)
                load_catalog(self.catalog)
        for request in (None, False, [], {"required": None}, {"optional": None}, {"required": True},
                        {"required": [None]}, {"optional": [MODE, MODE]}, {"required": [" " + TRANSFER]},
                        {"requried": [TRANSFER]}, {"required": [TRANSFER], "optional": [TRANSFER]},
                        {"required": [TRANSFER, TRANSFER]}, {"optional": ["action.unknown"]}):
            with self.subTest(request=request), self.assertRaises(ManifestError):
                self.write_app(request)
                load_subsystem_manifest(self.app)
        self.write_app({}, required=[TRANSFER])
        with self.assertRaisesRegex(ManifestError, "required must be a boolean"):
            load_subsystem_manifest(self.app)
        for document in (
            subsystem("component.test", platform={"catalog": "catalog.yaml"}),
            subsystem("app.test", requires={"platform": "component.platform_executor.v1"}),
        ):
            with self.assertRaises(ManifestError):
                load_subsystem_manifest(write(self.app, document))

    def test_package_cannot_redefine_a_standard_action(self):
        relative = "actions/action/material/transfer/v1.yaml"
        original = yaml.safe_load(resolve_spec_path(relative).read_text())
        write(self.root / relative, dict(original, effect="irreversible"))
        with self.assertRaisesRegex(ContractSpecError, "differs from the installed standard"):
            validate_package_spec_roots([self.root])

    def test_incompatible_vendor_meanings_block_the_same_binding(self):
        action_id = "action.acme.move.v1"
        original = yaml.safe_load(resolve_spec_path("actions/action/material/transfer/v1.yaml").read_text())
        for directory in ("app", "executor"):
            package = self.root / directory
            write(package / "package.yaml", {"contracts": {"spec_roots": ["spec"]}})
            definition = dict(original, id=action_id)
            if directory == "executor":
                definition["semantics"] = dict(definition["semantics"], completion="Command was accepted.")
            write(package / "spec/actions/action/acme/move/v1.yaml", definition)
        self.write_catalog([dict(ENTRY, id=action_id)])
        self.write_app({"required": [action_id]})
        with self.assertRaisesRegex(ManifestError, "incompatible definition"):
            load_deployment_manifest(self.deployment)

    def test_nested_vendor_layout_drift_is_detected_independently_of_semantics(self):
        action_id = "action.acme.move.v1"
        original = yaml.safe_load(resolve_spec_path("actions/action/material/transfer/v1.yaml").read_text())
        self.write_catalog([dict(ENTRY, id=action_id)])
        self.write_app({"required": [action_id]})
        for directory in ("app", "executor"):
            package = self.root / directory
            write(package / "package.yaml", {"contracts": {"spec_roots": ["spec"]}})
            definition = dict(original, id=action_id, input="msg.acme.move.v1/Input")
            write(package / "spec/actions/action/acme/move/v1.yaml", definition)
            message = {
                "id": "msg.acme.move.v1", "kind": "message_set", "version": 1,
                "messages": {
                    "Input": {"fields": [{"name": "rows", "type": "vector<Row>"}]},
                    "Row": {"fields": [{"name": "source", "type": "string"}]},
                },
            }
            if directory == "executor":
                message["messages"]["Row"]["fields"][0]["type"] = "uint32"
            write(package / "spec/messages/msg/acme/move/v1.yaml", message)
        with self.assertRaisesRegex(ManifestError, "incompatible payload"):
            load_deployment_manifest(self.deployment)
        message["messages"]["Row"]["fields"][0].update(type="string", description="Local display label")
        write(package / "spec/messages/msg/acme/move/v1.yaml", message)
        load_deployment_manifest(self.deployment)

    def test_frozen_codec_snapshot_prepares_payloads_without_changing_outer_contract(self):
        manifest = load_subsystem_manifest(self.app)
        lifecycle = lifecycle_for(manifest)
        with lifecycle.initialization():
            lifecycle.prepare_declarations()
        outer = lifecycle.contract_codecs["api.platform.v1"]
        self.assertEqual(set(outer), {"msg.platform.v1/Request", "msg.platform.v1/Reply"})
        for reference in action_message_refs(load_action(TRANSFER)):
            self.assertTrue(lifecycle.metadata()[reference]["fingerprint"])
        self.assertNotIn(load_action(PRESENCE)["observation"], lifecycle.metadata())
        body = {"source": "S1", "destination": "S2", "material_id": "M1"}
        reference = load_action(TRANSFER)["input"]
        data = lifecycle.codec.encode_message(reference, body)
        self.assertEqual(lifecycle.codec.decode_message(reference, data), body)
        manifest.action_hashes[TRANSFER] = "stale"
        with self.assertRaisesRegex(RuntimeError, "Action changed"):
            with lifecycle.initialization():
                lifecycle.prepare_declarations()
        self.assertEqual(lifecycle.metadata(), {})


def platform_task_vectors():
    """Exercise the Python client and native codecs used by the shared C++ conformance case."""
    from unittest.mock import patch

    from r2kernel.platform import Limits, PlatformClient
    from r2kernel.platform._wire import REPLY, REQUEST, Wire

    action = load_action(TRANSFER)
    wire = Wire({TRANSFER: action}, Limits())
    secret = bytes(range(32))  # Public deterministic test vector only.
    vectors = []
    identity = dict(action_id=TRANSFER, definition_hash=action["definition_hash"])
    task = dict(identity, task_id="task-1", request_key="key-1", cancel_requested=False)
    progress = wire.encode(action["feedback"], {"phase": "moving"})
    result = wire.encode(action["result"], {"location": "S2", "material_id": "M1"})
    replies = [
        dict(items=[dict(identity, kind="task", fingerprints=wire.fingerprints[TRANSFER])]),
        dict(items=[dict(task, state="running", revision=1, progress=progress)]),
        dict(items=[dict(task, state="succeeded", revision=2, payload=result)]),
        dict(ok=False, code="not_found"),
    ]

    def exchange(procedure, request):
        reply = dict(platform_id="cell", ledger_id="ledger-1", generation="epoch-1", ok=True, code="ok")
        reply.update(replies[len(vectors)])
        reply["signature"] = wire.signature(secret, procedure, reply, reply_to=request["nonce"])
        vectors.append({
            "procedure": procedure, "nonce": request["nonce"],
            "request_signature": request["signature"], "reply_signature": reply["signature"],
            "request": wire.encode(REQUEST, request).hex(), "reply": wire.encode(REPLY, reply).hex(),
        })
        return wire.decode(REPLY, bytes.fromhex(vectors[-1]["reply"]))

    with patch("r2kernel.platform.client.uuid.uuid4", side_effect=[
        SimpleNamespace(hex=f"{index:032x}") for index in range(1, 5)
    ]):
        client = PlatformClient(exchange, platform_id="cell", key_id="test", required=[TRANSFER],
                                secret=secret, clock=lambda: 1_800_000_000_000_000_000)
        first = client.submit_task(TRANSFER, {"material_id": "M1", "source": "S1", "destination": "S2"},
                                   request_key="key-1")
        assert first["progress"] == {"phase": "moving"}
        assert client.get_task(request_key="key-1")["result"] == {"location": "S2", "material_id": "M1"}
        assert client.get_task(request_key="missing") is None
    return vectors


def test_native_platform_task_wire_matches_cpp_parity_fixture():
    import json
    from sdk_parity_support import PARITY_DIR

    if not PARITY_DIR.is_dir():
        raise unittest.SkipTest("Shared SDK parity fixtures unavailable")
    fixture = json.loads((PARITY_DIR / "platform-task-v1.json").read_text(encoding="utf-8"))
    assert platform_task_vectors() == fixture
