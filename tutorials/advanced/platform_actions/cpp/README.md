# C++ App and Python platform fixture

Run from this directory on Linux. Use a C++17 compiler, CMake 3.20 or newer,
GNU `timeout`, the matching Python SDK, native communication library, public
specs and Control executable. Set `CPP_SDK` to the C++ SDK build directory or
the installed `lib/cmake/r2kernel_cpp` directory. Set `CONTROL` to the path
of `r2kernel-control` and `BUILD` to a disposable build directory outside the
source tree. Choose a short `TMPDIR` for the Unix socket paths.

```sh
cmake -S . -B "$BUILD" -Dr2kernel_cpp_DIR="$CPP_SDK"
cmake --build "$BUILD" --target platform_task_fixture
python run.py --binary "$CONTROL" --client "$BUILD/platform_task_fixture"
```

The harness starts a private loopback Control, a Python Compound and a
simulated executor. A separate C++ App calls the bound Procedure using
`PlatformTaskClient`. Python supplies fresh nonces and HMACs over private
pipes using a random key that stays in memory for one run. The pipes also
coordinate binding registration and simulator steps.

The App checks the paged catalog for the transfer Action and looks up an
unused request key. It submits the task, reads progress and the result, then
submits the same key again. Both providers should deliver part 7 to station B
with one dispatch. The arm reports `approach` and the conveyor reports
`plc_start`. Use `--device arm` or `--device conveyor` for a single provider.
The App timeout defaults to 30 seconds per provider and can be set with
`--timeout`. The fixture removes the temporary ledger on exit.
