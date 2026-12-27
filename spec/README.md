# R2Kernel Spec

This directory is the public, language-neutral contract source for R2Kernel.

It defines:

- message schemas under `messages/`
- API contracts under `apis/`
- public components under `components/`
- Action definitions for the Platform API under `actions/`
- default namespace-version resolution under `defaults.yaml`

It does not define transport internals or runtime-only control envelopes.

## Public Contract Scope

The public spec describes subsystem interoperability.

That means it covers:

- shared message families such as `msg.core.common.primitive.v1`,
  `msg.core.spatial.v1`, and `msg.core.kinematics.v1`
- API contracts such as `api.io.digital.output.v1`,
  `api.actuation.trigger.v1`, `api.locomotion.velocity.v1`, and
  `api.motion.manipulator.state.v1`
- public components such as `component.mobile_base.v1`,
  `component.manipulator.v1`, `component.perception.v1`, and
  `component.trigger_actuator.v1`

Runtime-internal message envelopes used by the timed control path are kept
outside this directory.

## Layout

- `messages/`
  - public message schema families
- `apis/`
  - API contracts that declare Events, Controls, Procedures, and
    Operations
- `components/`
  - public components composed of API contracts
- `actions/`
  - task, observation, state and session definitions with explicit versioned message references

Examples:

- `msg.core.spatial.v1` -> `messages/msg/core/spatial/v1.yaml`
- `api.io.digital.output.v1` -> `apis/api/io/digital/output/v1.yaml`
- `api.locomotion.velocity.v1` -> `apis/api/locomotion/velocity/v1.yaml`
- `component.mobile_base.v1` -> `components/component/mobile_base/v1.yaml`
- `action.material.transfer.v1` -> `actions/action/material/transfer/v1.yaml`

## Namespace Rule

Schema files follow namespace segments as directories, and the version is stored
as the leaf file name. A file's `id` always equals its path.

Examples:

- `msg.core.common.primitive.v1` -> `messages/msg/core/common/primitive/v1.yaml`
- `msg.motion.manipulator.v1` -> `messages/msg/motion/manipulator/v1.yaml`
- `api.motion.manipulator.state.v1` -> `apis/api/motion/manipulator/state/v1.yaml`
- `component.manipulator.v1` -> `components/component/manipulator/v1.yaml`

This keeps versioning local to each namespace instead of forcing one
repository-wide `v1/`, `v2/` split.

## Document Header

Every document starts with the same header:

```yaml
version: 1
id: msg.core.spatial.v1     # or api.*, component.*, action.*
kind: message_set           # api_contract, component, action
```

`defaults.yaml` uses `version: 1` and `kind: namespace_defaults` and has no
`id`.

## Identifier Ownership

Unqualified identifiers (`msg.<domain>.*`, `api.<domain>.*`,
`component.<name>.*`, `action.<domain>.*`) are reserved for the R2Kernel standard dictionary in this
directory. Standardness is determined by membership in this dictionary, not by
a naming heuristic.

Third parties and products use their own vendor segment:
`<kind>.<vendor>.*`, for example `api.acme.gripper.v1` or
`msg.acme.vision.v1`, published from their own package spec roots. Tutorial
and product-specific contracts belong to their package spec roots. They are not
part of the standard dictionary and do not make public R2Kernel compatibility
claims, and they never become standard by copying an unqualified identifier.

## Public Usage Rule

Use this boundary:

- `msg.*` for datatype references
- `api.*` for endpoint contracts, gateway public interfaces, and component
  conformance APIs
- `component.*` for component-role subsystem public compatibility bundles
- `action.*` for task, observation, state and session semantics on `api.platform.v1`

## Action definitions

Each Action identifies a type, effect, semantics, description and exact
versioned message references. Use `input`, `feedback` and `result` for a
task, `observation` for a read, and `input` and `observation` for a state or
session. An observation has effect `read_only`. Other Actions declare
`physical` or `irreversible`. Product-specific Actions such as
`action.acme.inspect.v1` follow these same rules in package spec roots.

Compute `definition_hash` as the lowercase SHA-256 hex digest of the complete
Action document encoded as compact UTF-8 JSON, with sorted keys, no extra
whitespace and unescaped Unicode. Codec fingerprints cover each message
layout separately. The provider catalog binds Action IDs to local code
and resource names. Replacing an implementation preserves the definition
hash when the public document stays unchanged.

Declare the selected Actions in the App's own subsystem manifest. Each
`api.platform.v1` requirement has an `actions` mapping. Both lists default to
empty and must be disjoint. Other interface types keep their existing shape.

```yaml
requires:
  platform:
    contract: api.platform.v1
    actions:
      required: [action.material.transfer.v1]
      optional: [action.cell.mode.v1]
```

The provider implements `component.platform_executor.v1` and declares its
local `platform.catalog`. A Compound can export `api.platform.v1` from this
bundle. Each Procedure's `semantics.request_fields` and `semantics.item_fields`
select additional fields from the shared `Request` and `Item` messages.
Required message fields always apply. Use `required` for mandatory fields,
`optional` for independent options, `one_of` for exactly one of the group,
and `together` for groups that must be present or absent as a whole.

## Defaults

`defaults.yaml` stores the release-level default namespace-version map. It
lists every public message namespace exactly once.

That map is a fallback for authoring convenience. Explicit `imports` in a schema
document remain the stronger pin.

## Checks

`scripts/spec/check_public_specs.py` validates the headers, ID-to-path rule,
import and default closure, `defaults.yaml` completeness, and that every
message set is reachable from at least one API or Action contract.

## Current Direction

The current direction is:

- public spec as the source of truth for shared contracts
- runtime implementations built on those contracts
- language-specific bindings layered above the same contract model

Detailed documentation lives under `docs/docs/spec`.
