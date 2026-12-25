# firmware/vendor

Published crates the firmware patches: esp-hal, esp-radio, esp-radio-rtos-driver, esp-println,
mbedtls-rs, wasmparser, wasmi, wasmi_ir.

**Not here:** anything not in a `<crate>.patch`: the rest is the published crate file for file.

**Layer:** chip, firmware only (`[patch.crates-io]`). Rule and reasons: [vendored
crates](../../docs/decisions/vendored-crates.md).

`./diff.sh [crate]` regenerates the patches (checksums are in the script). `host-patch.toml`
runs `apprt`'s tests on the patched runtime.
