# Call replay bench

## Decision

- A change to the call's uplink is measured on recorded calls before it goes to a board:
  `tools/callreplay` runs the chain on a capture, on the host, frame by frame. The chain is
  the device's code: echo control, level control, high-pass and voice detector, the session's
  barge-in and turns, the wire frames.
- A capture holds the microphone as captured, what the speaker played at the same moments,
  and the call's events: the server's, the playout, the turn record, mute. A bench build
  records it (`callcap`); a shipped image cannot.
- The server and the speaker are played back as recorded. After a decision that differs from
  the device's, the rest of the replay is the device's world.
- Recordings with people's voices stay local (`.target/captures/`). The repository has
  synthetic captures only, and their outputs are pinned: a refactor leaves them byte for byte.

## Why

- "It cut off the start of my sentence" and "it interrupted itself" happen in a few seconds
  of a call that cannot be repeated live. A capture can be replayed as often as needed, and
  the fix becomes a test.
- Board timings vary with code layout; the replay gives the same bytes every run.

## The numbers

- **False barge-ins:** what the station decided outside the caller's speech: cuts, ducks,
  gate openings. The device's own count is shown next to it; the server's cuts as recorded.
- **Clipped start:** from a known start of the caller's speech to the first block the echo
  gate let through (full duplex).
- **Echo:** the canceller's ERLE and leak. While only the bot speaks: how much the echo
  control takes away, and the level that is sent.
- **CPU:** host microseconds per 20 ms frame, by stage. Compare runs on one host only. On the
  device, cost is the `echo:` log line (µs per block) and the emulator's profile.

## Limits

- The replay starts with a new echo control and level control, so record the first call
  after a restart.
- Blocks and reads are cut as on the device; the times are the capture's, not the device's
  scheduling.
