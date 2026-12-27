"""Resolve each App and provider against its own package's spec roots."""
from __future__ import annotations

from dataclasses import replace
from pathlib import Path
from typing import Any

import yaml

from r2kernel.contract.action import load_action
from .model import ManifestError, SubsystemManifest


class SubsystemLoader(yaml.SafeLoader):
    """Prevent an inline Action declaration from being silently overwritten."""

    _duplicate = None
    _has_platform_binding = False

    def construct_mapping(self, node, deep=False):
        # Examine explicit keys before SafeLoader resolves YAML merge aliases.
        keys = set()
        for key, value in node.value:
            if key.tag != "tag:yaml.org,2002:str":
                continue
            if key.value == "contract" and value.value == "api.platform.v1":
                self._has_platform_binding = True
            if key.value in keys:
                self._duplicate = key
            keys.add(key.value)
        return super().construct_mapping(node, deep)

    def get_single_data(self):
        document = super().get_single_data()
        if self._has_platform_binding and self._duplicate is not None:
            line = self._duplicate.start_mark.line + 1
            raise ManifestError(f"Duplicate manifest key {self._duplicate.value!r} on line {line}")
        return document


def _catalog_path(manifest: Path, platform: Any) -> Path:
    if not isinstance(platform, dict) or "catalog" not in platform:
        raise ManifestError(f"{manifest}: missing platform.catalog")
    value = platform["catalog"]
    if not isinstance(value, str) or not value.strip() or Path(value).is_absolute() or ".." in Path(value).parts:
        raise ManifestError(f"{manifest}: platform.catalog must be a relative file name")
    resolved = (manifest.parent / value).resolve()
    if not resolved.is_relative_to(manifest.parent) or not resolved.is_file():
        raise ManifestError(f"{manifest}: platform.catalog must name an existing file within the manifest directory: {value}")
    return resolved


def attach_action_contracts(
    manifest: SubsystemManifest, document: dict[str, Any], *, deployed: bool = False
) -> SubsystemManifest:
    """Load the Actions that the subsystem offers or needs.

    deployed: a deployment lists the subsystem, so this process may not have the
    document of each of its Actions. Such an Action is only recorded then, and
    a binding that requires it fails.
    """
    provides = any(item.contract in ("component.platform_executor.v1", "api.platform.v1")
                   for item in manifest.provides.values())
    requirements = manifest.action_requirements
    if manifest.role == "app" and any(
        item.contract == "component.platform_executor.v1" for item in manifest.requires.values()
    ):
        raise ManifestError(f"{manifest.path}: an App must require api.platform.v1 for a platform executor")
    if (provides or "platform" in document) and (manifest.role != "component" or not provides):
        raise ManifestError(f"{manifest.path}: platform.catalog requires a platform provider Component")
    if requirements and manifest.role != "app":
        raise ManifestError(f"{manifest.path}: only an App can require api.platform.v1")
    if not provides and not requirements:
        return manifest

    catalog = {}
    unresolved = []
    try:
        if provides:
            from r2kernel.platform.catalog import load_catalog

            catalog = load_catalog(_catalog_path(manifest.path, document.get("platform")),
                                   unresolved=unresolved if deployed else None)
        actions = dict(catalog)
        for binding, request in requirements.items():
            for name in (*request["required"], *request["optional"]):
                if name in actions:
                    continue
                try:
                    actions[name] = load_action(name)
                except FileNotFoundError as exc:
                    if name not in request["required"]:
                        continue
                    if deployed:
                        unresolved.append(name)
                    else:
                        raise ManifestError(
                            f"{manifest.path}: unknown Action {name} in requires.{binding}.actions.required"
                        ) from exc
    except ManifestError:
        raise
    except (OSError, ValueError) as exc:
        raise ManifestError(f"{manifest.path}: cannot load platform contracts: {exc}") from exc
    return replace(
        manifest, platform_catalog=catalog,
        action_hashes={name: entry["definition_hash"] for name, entry in actions.items()},
        action_layout_hashes={name: entry["layout_hash"] for name, entry in actions.items()},
        unresolved_actions=tuple(sorted(set(unresolved))),
    )
