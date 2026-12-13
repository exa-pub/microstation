# tlsrec

The TLS 1.3 record layer for ChaCha20-Poly1305 after a handshake done elsewhere, decrypting
received records in place.

**Not here:** the handshake and certificates (MbedTLS in `firmware`), other suites, checking
received tags ([why](../../docs/decisions/tls-tag-not-checked.md)).

**Layer:** engine. Uses `chachapoly`; used by `firmware/netrun` and `firmware`.
