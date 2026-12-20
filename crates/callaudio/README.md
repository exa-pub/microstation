# callaudio

A call's audio between the microphone and the session: where the echo reference is in the
captured frame (`codec-internal`, `board-loopback`), the echo control of full-duplex boards,
the uplink's level control, the call's frame path (high-pass, encoder, voice detector) and its
way across the cores, and the speech kept behind the wake phrase.

**Not here:** the DSP blocks (`audiokit`), the session, barge-in and turns (`grokvoice`), who
owns the microphone and the audio task (`station`), drivers (`firmware`).

**Layer:** engine. Uses `audiokit` and `grokvoice`; used by `convo`, `station` and `firmware`.
How a change to it is measured: [call replay](../../docs/decisions/call-replay.md).
