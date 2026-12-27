"""Field constraints for the shared Platform Procedure request and reply item."""
from __future__ import annotations

from dataclasses import dataclass

from r2kernel.interface.loader import load_interface_spec
from r2kernel.spec_paths import relative_spec_path, resolve_spec_path

from .loader import ContractSpecError, load_api_contract_spec


@dataclass(frozen=True)
class FieldRules:
    required: frozenset[str]
    allowed: frozenset[str]
    one_of: frozenset[str]
    together: frozenset[str]

    def accepts(self, value) -> bool:
        fields = value.keys()
        return (self.required <= fields <= self.allowed
                and (not self.one_of or len(self.one_of & fields) == 1)
                and (not self.together & fields or self.together <= fields))


def _rules(endpoint, key, message) -> FieldRules:
    # Non-optional R2DEF fields apply to every procedure. Only optional fields
    # can be selected or made mandatory by the individual operation.
    rules = endpoint.semantics.get(key)
    label = f"{endpoint.name}.{key}"
    if not isinstance(rules, dict) or not rules or set(rules) - {"required", "optional", "one_of", "together"}:
        raise ContractSpecError(f"{label}: expected field constraints")
    required = {field.name for field in message.fields if not field.optional}
    available = {field.name for field in message.fields if field.optional}
    selected = set()
    for group, names in rules.items():
        minimum = 2 if group in ("one_of", "together") else 1
        if not isinstance(names, list) or len(names) < minimum:
            raise ContractSpecError(f"{label}.{group}: invalid field list")
        for name in names:
            if not isinstance(name, str) or name not in available or name in selected:
                raise ContractSpecError(f"{label}: unknown, repeated or common field {name!r}")
            selected.add(name)
    return FieldRules(frozenset(required.union(rules.get("required", ()))),
                      frozenset(required | selected), frozenset(rules.get("one_of", ())),
                      frozenset(rules.get("together", ())))


@dataclass(frozen=True)
class PlatformProcedure:
    request: FieldRules
    item: FieldRules


def load_platform_procedures() -> dict[str, PlatformProcedure]:
    api = load_api_contract_spec("api.platform.v1")
    path = resolve_spec_path(relative_spec_path("messages", "msg.platform.v1"))
    if path is None:
        raise ContractSpecError("Missing msg.platform.v1")
    messages = load_interface_spec(path).messages
    procedures = {}
    for endpoint in api.procedures:
        if (endpoint.request != "msg.platform.v1/Request" or endpoint.response != "msg.platform.v1/Reply"
                or endpoint.name in procedures):
            raise ContractSpecError(f"Invalid platform procedure {endpoint.name!r}")
        procedures[endpoint.name] = PlatformProcedure(
            _rules(endpoint, "request_fields", messages["Request"]),
            _rules(endpoint, "item_fields", messages["Item"]),
        )
    return procedures
