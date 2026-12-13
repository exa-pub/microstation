# TLS handshake: suites, key share, roots

MbedTLS does every handshake (`firmware/src/net/tls.rs`).

## Decisions

- **ChaCha20-Poly1305 first**, the only TLS 1.3 suite offered, so that `tlsrec` carries the
  records. On this chip it decrypts about 3.3 MB/s, AES-GCM about 0.5 MB/s.
- **Key share: P-256, then P-384. X25519 is not offered.** MbedTLS makes a P-256 share in
  56 ms, an X25519 one in 120 ms. Offering X25519 second does not work: the voice host then
  asks for it with a HelloRetryRequest, costing a round trip.
- **Session resumption** with `psk_dhe_ke`: tickets are kept per host in PSRAM and used once.
  A resumed handshake takes about 280 ms instead of about 900 ms; keys stay forward-secret.
  A failed resumption falls back to a full handshake and forgets the host's tickets.
- **Root CAs only** (`firmware/certs/`), never pinned leaves. Leaves rotate every 90 days;
  roots last decades. The set covers every CA the service and the update hosts may switch
  to ([firmware-updates.md](firmware-updates.md)).

## Consequences

- A host that refuses the offer is dialled once more with MbedTLS's whole list.
- MbedTLS's curve and bignum code runs from IRAM.
