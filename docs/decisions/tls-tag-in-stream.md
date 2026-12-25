# Received TLS records: the tag checked in stream

## Decision

On connections of `crates/tlsrec` (TLS 1.3, ChaCha20-Poly1305) every received record's
Poly1305 tag is checked, **without a record buffer**:

- Each piece of a record is decrypted where it lies (the radio's frame) and absorbed into
  the tag in the same pass; the plaintext goes up at once.
- When the 16-byte tag arrives it is compared in constant time. A mismatch fails the
  connection (`bad_record_mac`, sent to the peer on close); nothing more is delivered.
- Records of 1024 B or less are gathered whole anyway: they are acted on (data, tickets,
  KeyUpdate, alerts) only after their tag.

## End of a response only after its tag

Nothing that ends something is delivered before the tag that covers it:

- a streamed record's last data byte is held back until its tag;
- the connection ending inside a record is an error, not an end of stream.

An HTTP response ends with a record (the server has nothing more to send), so a
`Content-Length`, a last chunk or an end of stream is seen only once authenticated. A
package is chosen from the manifest, the image hashed and the slot switched only after that.

Consumers that act before the end: a call's audio and events, streamed reply text, spoken
replies, and the updater's checks of a package's first page (they can only refuse). What a
forged record carries can be played or shown until its tag, at most one record (16 kB); then
the connection fails. A WebSocket message that shares a record with later ones is acted on
before that record's tag.

## On for every connection, calls too

No switch. Poly1305 costs about two thirds of ChaCha20 (the station's assembly, 16 kB records
in internal RAM, 240 MHz):

| cycles per byte | ChaCha20 | Poly1305 | both, one pass | the reader, 1460 B pieces |
| --- | --- | --- | --- | --- |
| Core2 (ESP32) | 25.9 | 17.6 | 44.4 | 62.0 |
| ESP32-S3 | 23.4 | 15.4 | 40.6 | 54.6 |

A call that receives a 16 s answer (emulator, ChaCha20 host): 2 M more instructions per
second while the bot speaks, about 1 % of the APP core; no change in arrival, playout or
stack. The call's WebSocket carries events the station acts on, so it is checked too.

## Updates

The manifest arrives authenticated, and its SHA-256 pins the package: a changed package fails
its hash before the slot is switched. Packages stay unsigned by the owner's choice
([firmware-updates.md](firmware-updates.md)).
