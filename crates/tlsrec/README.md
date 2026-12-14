# tlsrec

The TLS 1.3 record layer for ChaCha20-Poly1305 after a handshake done elsewhere: received
records are decrypted in place and their tags checked in the same pass
([why so](../../docs/decisions/tls-tag-in-stream.md)).

**Not here:** the handshake and certificates (MbedTLS in `firmware`), other suites.

**Layer:** engine. Uses `chachapoly`; used by `firmware/netrun` and `firmware`.
