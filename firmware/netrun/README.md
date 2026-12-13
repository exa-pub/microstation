# netrun

The network core's hot code: IPv4 on the radio, the glue of our TCP, and a call's TLS reader on
the APP core, in the radio's frames.

**Not here:** protocol logic without I/O (`nettcp`, `tlsrec`); the handshake (`firmware`).

**Layer:** chip. Uses `nettcp` and `tlsrec`; used by `firmware`. Built at its own opt-level so
its loops inline.
