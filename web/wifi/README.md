# web/wifi

The WiFi setup page: one static file with no network requests that encrypts the password and
plays it as sound.

**Not here:** decoding (`crates/sonic`); the encoder is `crates/sonic-wasm`.

**Layer:** outside the image; served at `https://wifi.microstation.ai/`. Why:
[decision](../../docs/decisions/wifi-setup-by-sound.md).

`test/run.sh` builds the page and decodes its sounds with the station's receiver. `dist/` is
committed and deployed by CI.
