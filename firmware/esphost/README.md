# esphost

The ESP32-P4's WiFi: the ESP32-C6 on SDIO speaking ESP-Hosted. Owns the SD host's slot and
the C6's reset line; its received frames are the station's `RxFrame`s, read in place
([why](../../docs/decisions/esp-hosted.md)).

**Not here:** the protocol without I/O (`crates/esphosted`), the WiFi policy (`firmware`).

**Layer:** chip. Uses `esphosted`; used by `firmware/netrun` (frames) and `firmware` (control).
