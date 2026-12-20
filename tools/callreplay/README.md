# tools/callreplay

The call replay bench: a call's capture through the station's uplink chain on the host, frame
by frame, the same bytes every run, and its numbers. Why, and what the numbers mean:
[decision](../../docs/decisions/call-replay.md).

**Not here:** the chain itself (the crates it replays); recording on a board (`callcap` in a
bench build, `tools/hw/ws.py capture`).

**Layer:** host tool.

```sh
cargo run --release -- run CAPTURE [OUT_DIR]   # the report; OUT_DIR: wire frames, decisions
cargo run --release -- synth barge FILE        # a synthetic capture: bot_only, barge, half, loopback
```

Recordings of real calls stay out of the repository, in `.target/captures/` (or
`$CALLREPLAY_CAPTURES`); the tests replay them when they are there. A `NAME.digest` next to
`NAME.mscap` pins its outputs.
