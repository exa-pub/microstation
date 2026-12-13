# chachapoly

ChaCha20, Poly1305 and ChaCha20-Poly1305 (RFC 8439), with Xtensa assembly for the ESP32.

**Not here:** TLS records (`tlsrec`), any other cipher.

**Layer:** engine, no dependencies. Used by `tlsrec` and, through MbedTLS's `_ALT` hooks, by
MbedTLS in `firmware`.
