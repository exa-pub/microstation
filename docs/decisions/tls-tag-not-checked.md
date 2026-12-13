# Received TLS records: the tag is not checked

## Decision

On connections carried by `crates/tlsrec` (TLS 1.3, ChaCha20-Poly1305), received bytes are
decrypted where they lie and handed up at once. **Poly1305 is not computed; the tag is not
checked.**

## Why

A record holds up to 16 kB and its tag comes last. Checking it first means holding the whole
record:

- in a record buffer per connection (a copy, and memory), or
- in about 11 radio frames, more than a connection may hold.

Either way a call's audio would wait for each record to end.

## Still checked

- The handshake, in full, by MbedTLS: chain to the built-in roots, signature, Finished.
- Every record the station sends carries its tag.
- Short records (≤ 1024 B) are gathered whole and acted on by content type; a long record
  that is not application data ends the connection.
- Connections that stay with MbedTLS (TLS 1.2, AES-GCM) check tags as usual.

## Consequences

- Confidentiality is unchanged.
- An active attacker between the server and the access point could flip bits in received
  plaintext (chat text, call audio, downloads) without detection. They still cannot read it,
  learn keys or impersonate the server.
- Update packages carry the SHA-256 of their image: it catches corruption, but it is not a
  signature.
- Disclosed in the README's limitations.

Not taken: checking the tag after the fact. It would detect tampering only after the data was
used, at the cost of the second pass this avoids.
