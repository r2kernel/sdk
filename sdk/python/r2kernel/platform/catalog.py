"""Read the local platform catalog and the Action requirements of an App."""
from __future__ import annotations

from pathlib import Path
from typing import Any

from r2kernel.contract.action import load_action, read_action_document, validate_action_id
from r2kernel.contract.loader import ContractSpecError

__all__ = ["load_action", "load_catalog", "parse_action_requirements"]


def _names(values: Any, field: str) -> tuple[str, ...]:
    if not isinstance(values, list) or any(
        not isinstance(name, str) or not name or name != name.strip() for name in values
    ):
        raise ContractSpecError(f"{field} must be a list of nonempty names")
    if len(set(values)) != len(values):
        raise ContractSpecError(f"{field} contains duplicate names")
    return tuple(values)


def load_catalog(path: str | Path, *, unresolved: list[str] | None = None) -> dict[str, dict[str, Any]]:
    """Map Action IDs to validated contracts with local provider and resource names.

    An Action without a document is an error, unless the caller collects such IDs in unresolved.
    """
    doc = read_action_document(Path(path).read_text(encoding="utf-8"), source=str(path))
    if (set(doc) != {"kind", "version", "entries"} or doc["kind"] != "platform_catalog"
            or type(doc["version"]) is not int or doc["version"] != 1
            or not isinstance(doc["entries"], list) or not doc["entries"]):
        raise ContractSpecError(f"{path}: expected a version 1 platform_catalog with nonempty entries")
    catalog = {}
    unknown = []
    for entry in doc["entries"]:
        if not isinstance(entry, dict) or set(entry) != {"id", "provider", "resources"}:
            raise ContractSpecError(f"{path}: each entry requires id, provider and resources")
        action_id = entry["id"]
        validate_action_id(action_id)
        if action_id in catalog or action_id in unknown:
            raise ContractSpecError(f"{path}: duplicate Action {action_id}")
        provider = entry["provider"]
        if not isinstance(provider, str) or not provider or provider != provider.strip():
            raise ContractSpecError(f"{path}: invalid provider for {action_id}")
        resources = _names(entry["resources"], f"{action_id}.resources")
        try:
            action = load_action(action_id)
        except FileNotFoundError:
            if unresolved is None:
                raise
            unknown.append(action_id)
            continue
        if action["type"] != "observation" and not resources:
            raise ContractSpecError(f"{path}: {action_id} requires at least one resource")
        catalog[action_id] = {**action, "provider": provider, "resources": resources}
    if unresolved is not None:
        unresolved.extend(unknown)
    return catalog


def parse_action_requirements(value: Any, *, field: str) -> dict[str, tuple[str, ...]]:
    """Read the inline Action lists for one api.platform.v1 requirement."""
    if not isinstance(value, dict) or set(value) - {"required", "optional"}:
        raise ContractSpecError(f"{field} must be a mapping containing only required and optional lists")
    required = _names(value.get("required", []), f"{field}.required")
    optional = _names(value.get("optional", []), f"{field}.optional")
    if set(required).intersection(optional):
        raise ContractSpecError(f"{field} lists a required Action as optional")
    for action_id in required + optional:
        validate_action_id(action_id)
    return {"required": required, "optional": optional}
