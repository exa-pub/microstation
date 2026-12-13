# TCP receive window

## Decision

- The right edge announced is **what the reader has taken + W**; it never moves back.
- **W = 1.2 MB/s × the shortest round trip seen**, between 24 kB and 128 kB
  (`CONFIG` in `firmware/netrun/src/tcp.rs`).
- A call's connection also limits W to what its playout can take soon.

## Where the bytes wait

- In-order segments stay in their radio frame, at most 8 frames per connection.
- Segments after a gap, or behind a full park, are copied to PSRAM (80 per connection,
  128 in all).
- A compile-time assert checks that the park and the store hold more than the largest
  window: our TCP never drops a segment for lack of room.

## Rejected: the access point's queue as a buffer

With the ring full the MAC sends no block-ack, and the access point retries. That could
extend the window, but its rate control reads each missing block-ack as a bad channel:

- it fell to 6 Mbit/s within a 20 ms hold, to 1 Mbit/s from 30 ms;
- it took up to 150 ms to climb back, and from about 24 ms it gave frames up.

What remains is a **safety valve of at most 15 ms** (`rxpace::HOLD_LIMIT_US`), only while the
network task's queue is nearly full. A slow reader never causes a hold.

## Why these numbers

- 24 kB for near hosts: a larger window for everyone lost segments nearby.
- 128 kB reads a host 110 ms away at about 760 kB/s, against about 470 kB/s with
  600 kB/s × RTT up to 96 kB (Core2, bench access point).
