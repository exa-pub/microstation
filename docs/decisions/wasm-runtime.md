# App runtime: wasmi, interpreted, validated on the device

## Decision

Apps are standard WebAssembly modules run by **wasmi 2.0.5** (`crates/apprt`):

- **validated and translated on the device**, eagerly: the sandbox never trusts whoever built
  the module;
- **fuel-metered slices** of 20,000 units, then a yield to the async executor; watchdog and CPU
  share are counted in fuel;
- **resumable host calls**: a blocking import parks the guest with its stack, so app code is
  plain blocking code.

## Why

An app must not crash the firmware, hold a core or exhaust memory, on a chip with no MMU
isolation, little RAM and a cooperative executor.

Rejected:
- tinywasm: beta, about twice as slow, cannot suspend in a host call;
- wasmtime/Pulley: no fibers on Xtensa;
- wasm3, WAMR, MicroPython: need a C toolchain; cannot pause a slice (WAMR traps);
- translating on a server: wasmi has no serialised form, and the sandbox would trust the
  server.
- lazy translation: running out of fuel during it is not resumable.

## Flash diet

Three vendored patches cut about 146 kB of code: a compile-time mask of WebAssembly proposals
(wasmparser), eager validated translation only (wasmi), out-of-line encoders (wasmi_ir).
The wasmi crates build at `opt-level = "s"`: 14 kB more than `"z"`, about 35 % fewer
instructions per unit of fuel.

## Rules

- `apprt` keeps `CompilationMode::Eager` and `Module::new`.
- The proposal mask contains every proposal `apprt` enables.

## Consequences

About 22× slower than native: fine for clocks and widgets. A small app costs about 18 kB plus
twice its code size plus its linear memory.
