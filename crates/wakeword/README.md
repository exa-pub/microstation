# wakeword

The "Hey Grok" detector: 16 kHz PCM in, at most one detection per utterance. Integer only, no
heap, weights in flash.

**Not here:** the listening policy and the cloud confirmation (`station`), training
(`tools/wakeword-train`).

**Layer:** engine, no dependencies. Used by `station` and `tools/wakeword-train/ffi`. Data
licences: [notice](../../docs/decisions/wake-word-training-data.md).
