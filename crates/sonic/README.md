# sonic

WiFi password by sound: the station's receiver, key and QR link, and the page's encryption and
modulation, chime and classic.

**Not here:** the setup page itself (`web/wifi`), the session on the station (`station`).

**Layer:** engine. No dependencies here; used by `station`, `sonic-wasm`, `tools/hostsim`. Why:
[decision](../../docs/decisions/wifi-setup-by-sound.md).

Robustness tables: `cargo run --release --features sim --example robustness -- 100 "" chime`.
