"""Versioned Action documents use the same search roots and snapshot as the public API."""
from __future__ import annotations

import hashlib
import json
import re
from typing import Any

import yaml

from r2kernel.interface.loader import load_interface_spec
from r2kernel.spec_paths import read_spec_text, relative_spec_path, resolve_spec_path
from .loader import ContractSpecError


_ACTION_ID = re.compile(r"action(?:\.[a-z][a-z0-9_]*){2,}\.v[1-9][0-9]*")
_MESSAGE_REF = re.compile(r"msg(?:\.[a-z][a-z0-9_]*)+\.v[1-9][0-9]*/[A-Za-z_][A-Za-z0-9_]*")
_DIRECTIONS = {
    "task": ("input", "result", "feedback"),
    "observation": ("observation",),
    "state": ("input", "observation"),
    "session": ("input", "observation"),
}
_SEMANTICS = {
    "task": ("preconditions", "completion", "cancel"),
    "observation": ("source", "freshness"),
    "state": ("target", "observed"),
    "session": ("frame", "units", "expiry"),
}


class _StrictLoader(yaml.SafeLoader):
    def construct_mapping(self, node, deep=False):
        keys = set()
        for key, _ in node.value:
            name = self.construct_object(key)
            if not isinstance(name, str) or not name.strip() or name in keys:
                raise ContractSpecError(f"Expected unique nonempty string keys, found {name!r}")
            keys.add(name)
        return super().construct_mapping(node, deep)


def read_action_document(text: str, *, source: str) -> dict[str, Any]:
    try:
        doc = yaml.load(text, Loader=_StrictLoader)
    except (yaml.YAMLError, ContractSpecError) as exc:
        raise ContractSpecError(f"{source}: invalid document: {exc}") from exc
    if not isinstance(doc, dict):
        raise ContractSpecError(f"{source}: expected a mapping")
    return doc


def validate_action_id(action_id: str) -> None:
    if not isinstance(action_id, str) or not _ACTION_ID.fullmatch(action_id):
        raise ContractSpecError(f"Expected a versioned Action id, found {action_id!r}")


def action_message_refs(action: dict[str, Any]) -> tuple[str, ...]:
    """Ordered references to prepare before sealing the subsystem codec context."""
    return tuple(action[field] for field in _DIRECTIONS[action["type"]])


def _layout_hash(doc: dict[str, Any]) -> str:
    """Compare normalized field layouts in source-only manifest tools.

    Runtime compatibility uses the native codec fingerprints. This check only
    visits messages reachable from the Action, ignoring docs and unrelated types.
    """
    action_id = doc["id"]
    namespaces = {}
    fields = {}
    visiting = set()

    def visit(reference: str) -> None:
        if not isinstance(reference, str) or not _MESSAGE_REF.fullmatch(reference):
            raise ContractSpecError(f"{action_id}: expected a versioned message reference, found {reference!r}")
        if reference in fields:
            return
        if reference in visiting:
            raise ContractSpecError(f"{action_id}: cyclic message dependency {reference}")
        visiting.add(reference)
        namespace, name = reference.split("/")
        if namespace not in namespaces:
            message_path = resolve_spec_path(relative_spec_path("messages", namespace))
            if message_path is None:
                raise ContractSpecError(f"{action_id}: missing message set for {reference}")
            namespaces[namespace] = load_interface_spec(message_path)
        spec = namespaces[namespace]
        if spec.id != namespace or name not in spec.messages:
            raise ContractSpecError(f"{action_id}: unresolved message {reference}")
        layout = []
        for field in spec.messages[name].fields:
            layout.append((field.name, field.type, field.optional))
            # The interface loader qualifies local types and resolves imports.
            inner = field.type
            while inner.endswith("_array") or inner.startswith(("vector<", "array<")):
                if inner.endswith("_array"):
                    inner = inner[:-6]
                elif inner.startswith("vector<"):
                    inner = inner[7:-1]
                else:
                    inner = inner[6:-1].rpartition(",")[0]
            if "/" in inner:
                visit(inner)
        fields[reference] = layout
        visiting.remove(reference)

    for reference in action_message_refs(doc):
        visit(reference)
    return hashlib.sha256(json.dumps(fields, sort_keys=True).encode()).hexdigest()


def load_action(action_id: str) -> dict[str, Any]:
    """Resolve one public or vendor Action and check every payload declaration."""
    validate_action_id(action_id)
    path = resolve_spec_path(relative_spec_path("actions", action_id))
    if path is None:
        raise FileNotFoundError(f"Unknown action: {action_id}")
    doc = read_action_document(read_spec_text(path), source=str(path))
    if (type(doc.get("version")) is not int or doc["version"] != 1
            or doc.get("kind") != "action" or doc.get("id") != action_id):
        raise ContractSpecError(f"{path}: expected action {action_id} with version 1")
    kind = doc.get("type")
    if not isinstance(kind, str) or kind not in _DIRECTIONS:
        raise ContractSpecError(f"{action_id}: unsupported action type {kind!r}")
    expected = {"version", "id", "kind", "description", "type", "effect", "semantics", *_DIRECTIONS[kind]}
    if set(doc) != expected:
        raise ContractSpecError(f"{action_id}: missing or unexpected fields {sorted(set(doc) ^ expected)}")
    if not isinstance(doc["description"], str) or not doc["description"].strip():
        raise ContractSpecError(f"{action_id}: description must be a nonempty string")
    effects = ("read_only",) if kind == "observation" else ("physical", "irreversible")
    if doc["effect"] not in effects:
        raise ContractSpecError(f"{action_id}: invalid effect for {kind}")
    semantics = doc["semantics"]
    if (not isinstance(semantics, dict) or set(_SEMANTICS[kind]) - semantics.keys()
            or any(not isinstance(value, str) or not value.strip() for value in semantics.values())):
        raise ContractSpecError(f"{action_id}: semantics requires nonempty values for {_SEMANTICS[kind]}")
    canonical = json.dumps(doc, sort_keys=True, ensure_ascii=False, separators=(",", ":"))
    return {**doc, "definition_hash": hashlib.sha256(canonical.encode()).hexdigest(), "layout_hash": _layout_hash(doc)}
