# audiokit

Voice DSP: echo canceller, voice detection, barge-in, turn taking, playout, resampling, volume,
WAV and MP3 decoding.

**Not here:** drivers, protocols, the choice of who owns the microphone (`station`).

**Layer:** engine. No dependencies here; used by `grokvoice`, `callaudio`, `convo`, `station`
and `firmware`.
