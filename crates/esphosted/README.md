# esphosted

The host side of ESP-Hosted, the protocol between the ESP32-P4 and the ESP32-C6 that is its
WiFi: the 12-byte frames on the transport, the start-up handshake, and the RPC messages a
station needs, written by hand. Slave versions 1.4 to 3.0
([support](../../docs/decisions/esp-hosted.md)).

**Not here:** the SDIO transport and the tasks (`firmware/esphost`).

**Layer:** protocol. Uses nothing; used by `firmware/esphost`.
