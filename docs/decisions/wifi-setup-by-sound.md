# WiFi setup by sound

## Decision

The station shows a QR code. The phone opens a static page from it, types the password, and
the page plays it, encrypted, as a short sound that the station decodes.

Rejected:
- an access point with a captive portal: the phone leaves its network and warns;
- Bluetooth: an app on the phone and a second radio stack in a tight budget.

## Two sounds

- **Chime** (default): pentatonic, pleasant, 10–18 s.
- **Classic** multi-tone (6–10 s, harsh): fallback for noisy or echoing rooms, where it
  decodes far better. The page offers it under the main button.
- The station always listens for both: the user changes nothing on the device.
- The classic waveform never changes; tests check it against stored hashes.

## The `?v=2` link

- The QR link carries `?v=2`: the firmware understands the chime.
- Without it (older firmware) the page plays only the classic sound.
- So one deployed page serves every firmware version.

## Encryption

- The station makes an ephemeral X25519 key per session; its public key is in the link's
  fragment, which browsers never send to a server.
- The page makes its own key, derives key and nonce with HKDF-SHA256 over both keys and the
  SSID, and seals the password with ChaCha20-Poly1305 (8-byte tag).
- The page makes no network requests.

## Consequences

- No app, no mode switch, no typing.
- A recording is useless, and fails in any later session.
- Not authenticated: whoever sees the screen can send a password. The password's length
  bucket and the SSID are visible.
- Depends on the hosted page (`wifi.microstation.ai`; `STATION_SONIC_URL` points elsewhere).
- The chime is weaker at a distance: page and screen say to hold the phone close.
