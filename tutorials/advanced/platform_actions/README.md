# One App on two cells

Run this example from this directory. Use the matching Python SDK, native
`libr2kernel_comm`, public spec and CLI from the same build. No hardware is
required. The examples use temporary ledgers and fresh random keys.

## Run the Cleaner Apps

From this directory, point `CONTROL` at the matching Linux
`r2kernel-control` executable and run the following command.

```sh
python run_cleaner.py --binary "$CONTROL"
```

Use `--app teleop`, `--app radar` or `--app learned-radar` to select one
deployment. Each run creates a private Control, a loopback arena, temporary
keys and a fresh ledger. Each Component and the Compound run in separate
processes. The exercise uses the App's SDK calls, leaving the browser and
managed resource service out of the test.

Teleop drives, stops, grabs a sample and checks that exactly one object was
disposed of in the arena. It leaves one reference unattended to test expiry.
Radar reads detections and requests a goal 5 cm ahead. Learned Radar checks pose freshness, surveys one
sweep and executes a policy step. Each run prints the Action IDs negotiated over the single App binding.

## Inspect the deployment

```sh
r2kernel deploy validate arm-deployment.yaml
r2kernel deploy plan conveyor-deployment.yaml
r2kernel deploy validate mobile-deployment.yaml
```

The arm and conveyor deployments use the same [App manifest](app.yaml),
[App code](transfer.py) and [Compound export](compound.yaml).
Follow the two bindings from `app.production.platform` through
`compound.cell.platform` to the selected Component. The production App requires
transfer and station presence. It can also use mode changes when available.
The drive Action is optional here and absent on both cells. The mobile App
requires that Action and uses the same Compound export.

## Simulate the providers

```sh
python demo.py
```

This uses the SDK deployment resolver and native typed encoding in both
directions with in-process calls. The App submits order 7, polls its task ID,
repeats the same request key and checks both stations. Look for the different
phase names, the same part at station B, `dispatches=1` on each cell, and
`observed mode: manual` after the task releases the transfer zone.

## Exercise real local bindings on Linux

Set `CONTROL` to the path of the matching `r2kernel-control` executable.

```sh
python run_control.py --binary "$CONTROL"
python drive.py --binary "$CONTROL" --hz 20 --count 100 --ttl-ms 500
```

Each run starts a private loopback Control process with a temporary socket,
ordinary scheduling and the resource service disabled. The App, Compound
and Component are SDK subsystem instances in one Python process. The test
registers their bindings and calls the provider through the Procedure transport.
No deployed service configuration is changed.

To use a separately compiled App, follow the
[C++ client instructions](cpp/README.md). The C++ fixture also checks recovery
by request key and duplicate submission against both Python providers.

The mobile simulation sends one signed velocity reference and reads one
observation per cycle. It checks the applied sequence, stops sending, verifies
the simulated drive's independent expiry and then asks the Executor to expire
the lease. The output reports median and 95th percentile round-trip times and
cycles that finished after their scheduled deadline. Try `--hz 50` to measure
the overhead on your host. These are development measurements. The physical
controller must enforce motion limits, deadlines and stop or hold behavior
independently of this loop.

For restart tests, persist the Executor ledger and retain its ID alongside
the request key in the App. Reuse the same platform and owner identities.
The tutorial deliberately discards the temporary ledger on exit.
