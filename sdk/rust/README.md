# R2Kernel Rust SDK

Write R2Kernel subsystems in Rust. A Rust subsystem works with Python and C++
subsystems of the same release. A program written for 1.1.0 compiles with every
later 1.x release; the guide lists the exceptions.

The documentation has a guide, *Rust SDK*. This file shows the shortest
way to a running subsystem.

## What you need

- Linux and Rust 1.85 or later. The compiler of Ubuntu 24.04 is older; use rustup.
- An R2Kernel installation of the same release to **run** the program. A PC
  without R2Kernel can build it, because the program opens `libr2kernel_comm.so`
  when it starts. It looks in `$R2KERNEL_PREFIX/runtime/lib`, by default
  `/opt/r2kernel/runtime/lib`.

## A first subsystem

`Cargo.toml`, with the path of your checkout:

```toml
[dependencies]
r2kernel = { path = "<checkout>/sdk/rust" }
```

`subsystem.yaml`, in the folder where you start the program:

```yaml
kind: r2kernel.subsystem
version: 1
subsystem: {name: component.counter, role: component}
provides:
  counter:
    visibility: internal
    contract: example.counter.v1
    endpoints:
      publishes: [count]
      procedures: [set_count]
```

`src/main.rs`:

```rust,no_run
use std::process::ExitCode;
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::Arc;

use r2kernel::msg::core::common::primitive::v1::Int32Value;
use r2kernel::role::Component;
use r2kernel::{Context, Error, Options, Result, Subsystem};

#[derive(Default)]
struct Counter {
    count: Arc<AtomicI32>,
}

impl Subsystem for Counter {
    type Role = Component;

    fn on_initialize(&self, ctx: &Context<Component>) -> Result<()> {
        ctx.register_event_publish_sized::<Int32Value>("count", 64)?;
        let count = Arc::clone(&self.count);
        ctx.register_procedure("set_count", move |call, request: Int32Value| {
            if request.value < 0 {
                return Err(Error::refused("negative", "the count starts at zero"));
            }
            let previous = count.swap(request.value, Ordering::Relaxed);
            call.context().publish_event("count", &request)?;
            Ok(Int32Value { value: previous })
        })
    }

    fn on_start(&self, ctx: &Context<Component>) -> Result<()> {
        ctx.publish_event("count", &Int32Value { value: self.count.load(Ordering::Relaxed) })
    }

    fn on_terminate(&self, _: &Context<Component>) -> Result<()> {
        Ok(())
    }

    fn on_reset(&self, _: &Context<Component>) -> Result<()> {
        self.count.store(0, Ordering::Relaxed);
        Ok(())
    }
}

fn main() -> ExitCode {
    r2kernel::run(Options::from_args("component.counter"), Counter::default())
}
```

`run` reads the manifest, registers the subsystem, starts it and ends it on
SIGTERM or SIGINT.

[examples/imu_gateway](examples/imu_gateway/main.rs) is a Gateway for an IMU. It has a
simulated sensor and shows how a device thread and the handler share their data.

## Folders

- `src/`: the SDK, the crate `r2kernel`. `src/msg/` has the standard messages and
  is generated.
- `codegen/`: the crate `r2kernel-build`. Your build script uses it to make Rust
  types from your own spec files. The documentation of that crate shows how.
- `examples/`: a complete Gateway.
- `testdata/`: files for the tests.

## Work on the SDK

The tests need the runtime library, but no running Control:

```sh
R2KERNEL_PREFIX=<prefix> cargo test --workspace
cargo run -p r2kernel-build --bin r2kernel-standard-messages -- --check
```

The second command reports when the generated messages differ from the spec files.
Leave out `--check` to write them again.
