# Cleaner Robot Tutorial

This directory is the public runnable R2Kernel tutorial. It builds one composed
cleaner robot in a provided 2D simulation world, then runs applications against
that robot through R2Kernel subsystem, package, binding, and deployment flows.

The tutorial root is intentionally flat so installed users can start from
`<prefix>/tutorials` without first choosing between multiple example trees.
`<prefix>` is the install prefix (`/opt/r2kernel` by default).

## Layout

- `run_sim_world.py`
  - starts the provided simulator and browser world viewer
- `frontend/`
  - static browser view for the tutorial world
- `simulator/`
  - provided 2D world and support API
- `subsystems/`
  - gateway, component, compound, and app subsystem package roots
- `lib/`
  - shared Python modules used by the tutorial subsystems and simulator
- `spec/`
  - package-local Cleaner Actions and the digital-I/O API
- `config/`
  - tutorial fixture configuration
- `deployments/`
  - staged and full deployment manifests
- `learning/radar_policy/`
  - CPU training and held-out closed-loop evaluation for the learned radar policy
- `robot/`
  - robot platform declaration material
- `advanced/resource_control/`
  - advanced host resource-control variants for the same tutorial environment
- [Platform Actions](advanced/platform_actions/README.md)
  - use one App with two transfer providers and measure mobile lease updates
- `support/`
  - helper code used by tutorial, benchmark, and QA commands, including the
    C++ fixture build CLI
- `CMakeLists.txt`
  - C++ support target and transport fixture executables
- `tests/`
  - tutorial-local simulation tests

Low-level declaration and transport fixtures are not part of the user tutorial
surface. They live under `fixtures/` in the source workspace and are published
as `tools/qa/fixtures` for release regression and benchmark support.

## Start

From an installed runtime:

```bash
. <prefix>/env.sh
cd <prefix>
python3 tutorials/run_sim_world.py
```

Then follow the documentation under **Develop -> Cleaner Robot Tutorial**.

For editable development, copy `<prefix>/tutorials` to a writable working
directory or work from the source checkout.

## One App binding, three behaviors

All three Apps bind `platform` to `compound.cleaner.platform` using
`api.platform.v1`. The Compound selects
[`component.cleaner_executor`](subsystems/component.cleaner_executor/subsystem.yaml).
Its [catalog](subsystems/component.cleaner_executor/catalog.yaml) maps Actions
to existing Components. The executor reserves the same base for manual driving
and goal navigation. The Compound continues to own the spatial mounts.

| Deployment | Additional Actions beyond arm, gripper and disposal |
| --- | --- |
| [Teleop](deployments/teleop.deployment.yaml) | Drive session |
| [Radar](deployments/radar.deployment.yaml) | Radar observation and navigation task |
| [Learned Radar](deployments/learned-radar.deployment.yaml) | Radar and pose observations, drive session |

From the installation prefix, inspect the selected Actions before starting
one deployment. Keep the simulation world running in another terminal.

```sh
r2kernel deploy plan tutorials/deployments/radar.deployment.yaml
r2kernel deploy up tutorials/deployments/radar.deployment.yaml
r2kernel subsystem bindings
```

Look for `app.cleaner.radar.platform` bound to `compound.cleaner.platform`.
Use `r2kernel deploy down tutorials/deployments/radar.deployment.yaml`
before changing Apps. The [local integration exercise](advanced/platform_actions/README.md#run-the-cleaner-apps)
can check all three Apps with an isolated Control process.

The simulation uses a single OS account for the executor and Apps. The
executor creates random per-App signing keys in `/tmp/r2kernel-cleaner-<uid>`
with owner-only access. Set `R2KERNEL_CLEANER_KEY_DIR` to the same absolute
private directory for all processes when running the source examples.
This demo assumes processes under that account trust one another.
The ledger lives in the executor's user data directory. A task marked
`reconciliation_required` retains the affected resource. The executor never
repeats a disposal pulse. A `failed` disposal has its output confirmed off, so
you can burn again. The gripper reports its state, and an uncertain navigation
is stopped. Their tasks resolve themselves, also after a restart. A gripper
command without effect ends as `failed` after 2 seconds. The arm and
the incinerator do not resolve themselves. Check the simulated state, then free
the resource. The first command shows the task ID.

```text
r2kernel subsystem reservations
r2kernel subsystem release component.cleaner_executor <task> --reason "burner is off"
```

Stop and Pause of the executor repeat the stop of every device for up to 1.5
seconds. When a device has not confirmed it by then, the executor becomes
`Faulted` and continues to repeat the stop. Run Stop or Reset again when the
device answers or after you have released the resource.

A task runs in its Component, not in the executor. If the executor process ends
unexpectedly, the robot finishes a navigation that has started, and the Stop of
the App cannot reach it. Stop the Component directly, or start the executor
again, which stops an uncertain navigation.

```text
r2kernel subsystem stop component.navigation
```

See [cleaner_platform.yaml](config/cleaner_platform.yaml) for simulation
timing and disposal approval. The drive lease defaults to 1 second. Each
velocity reference expires at the gateway within 500 ms even if the App exits.

## Model-based radar application

`app.cleaner.learned_radar` is a behavior-cloning MLP that consumes the same
0.30 m radar observations as the rule-based radar application. When no target
is visible it generates active-exploration body-motion references; after a
target is detected it generates approach references. The App sends SI velocity
references over a drive session. The executor issues timed Controls to the
mobile Component, which owns the gateway commands. Grasping and disposal
run as tasks through the same platform binding.

Select `deployments/learned-radar.deployment.yaml` to run this application
with the installed runtime. In the frontend,
choose **Reset with far target** to start with the only target outside radar
range. The Learned Policy panel separates the model-proposed reference from the
value accepted by `component.mobile`.
