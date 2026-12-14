# grokvoice

Voice protocols of the Grok service: real-time calls over WebSocket, dictation, text to speech,
and the call harness messages.

**Not here:** DSP, the microphone's path and audio devices (`audiokit`, `callaudio`, `station`); call control and tools policy
(`convo`).

**Layer:** protocol. Uses `grokpb` and `audiokit`; used by `callaudio`, `convo`, `station`, `firmware`,
`tools/grokctl`. Rates: [decision](../../docs/decisions/call-audio-rates.md).
