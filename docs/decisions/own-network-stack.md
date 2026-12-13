# Own network stack: TCP, IPv4 and TLS records

## Decision

- **Own IPv4 client and TCP** (`crates/nettcp`, run by `firmware/netrun`).
- **Own TLS 1.3 record layer** (`crates/tlsrec`) for ChaCha20-Poly1305, decrypting in place.
  MbedTLS keeps the handshakes and TLS 1.2.
- **Own WiFi receive ring** on the ESP32 ([wifi-rx-ring.md](wifi-rx-ring.md)).
- Espressif's WiFi library keeps everything else: association, WPA2, management, power save,
  transmit, rate control, the PHY.

## Why

With smoltcp, embassy-net and the library's receive path, on a 4 MB-PSRAM ESP32:

- a received byte was copied up to five times;
- smoltcp's window is a socket buffer: 128 kB of PSRAM per connection, and a call keeps up to
  six connections open;
- smoltcp dropped frames itself when a socket was full, so the radio could not push back.

Now a received byte waits in the radio frame it came in until its reader takes it, and is
decrypted there. Only exceptions are copied ([receive-window.md](receive-window.md)).

## Not done

- **Own transmit path:** an estimated 1.5–2.5 % of core 0 in a call, and it would have to
  share the library's transmit slots, sequence numbers and CCMP packet numbers.
- **listen, IPv6, keep-alive:** the station is a client.

## Consequences

- The project maintains TCP, DHCP and DNS, with host tests against scripted peers.
- No receive buffer per connection.
