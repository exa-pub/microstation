# Evaluation of the shipped wake-word models

## Method

- **Positives:** 3,878 clips of the phrase from 181 held-out synthetic voices (Piper voices
  outside the training split, and the whole Kokoro engine, which training never used), clean
  and at 20, 10, 5 and 0 dB SNR, and in simulated rooms at 0.3–4 m.
- **Negatives:** 27.7 h of held-out recorded audio: read and noisy speech, Russian speech,
  meetings, music, noise and TV-like mixes. Synthetic speech is reported apart.
- **Detector:** the Rust streaming detector with its gate (`evaluate.py`).
- **Presets:** chosen on other audio (`thresholds.py`: 25 h of validation tails and 40 h of
  unseen YouTube audio) for at most 0.5 / 0.1 / 0.03 false accepts per hour.
- No recording of a real person saying the phrase.

## The shipped presets

Detection in percent; false accepts per hour of the recorded test audio.

| Model | Preset | False accepts/h | ≥ 10 dB | 5 dB | Clean |
| --- | --- | --- | --- | --- | --- |
| `m` (default) | relaxed | 0.76 | 94.8 | 85.9 | 97.4 |
| `m` (default) | default | 0.11 | 89.3 | 74.9 | 93.5 |
| `m` (default) | strict | 0.04 | 82.2 | 65.1 | 87.7 |
| `s` | default | 0.22 | 87.0 | 69.5 | 91.7 |
| `l` | default | 0.22 | 90.2 | 76.3 | 94.6 |
| `exact` | default | 0.11 | 81.2 | 68.1 | 86.0 |

`m` is the default: `l` is not better beyond the noise of the measurement, `s` loses 2–5
points. Default model, default preset, ≥ 10 dB: English voices 90.5 %, the Russian voice 82 %;
the phrase alone 93 %, inside running speech 82 %; 90–93 % at 0.3–4 m. Latency: median 100 ms
after the final /k/, 99 % within 320 ms.

## Confusables

Near confusables are not trained as negatives in the wide models (`s`, `m`, `l`): training them
capped detection near 70 % at 0.2 false accepts per hour. The station's speech-to-text
confirmation rejects them. Default model and preset, clean / 10 dB:

- "grok" alone 4 / 2 %; "hey" alone, "hey Siri", "Alexa" 0 %; "hey Google" 3 / 10 %.
- "hey guys" 8 / 27 %; "hey Greg" 28 / 36 %; "hey dog" 49 / 76 %.
- "hi Grok" 93 / 71 %; "hey grog" 86 / 95 %.

`exact` triggers on 23 % of the confusable trials instead of 52 %, and misses the phrase about
twice as often.

## Known weaknesses

- **Synthetic positives only.** Whispered, shouted and children's voices are not represented.
- **Device voice:** about 12 false accepts per hour on synthetic speech that mentions Grok.
  The station does not listen while it plays sound.
- **False-accept rates below about 0.1 per hour** cannot be resolved with this much test
  audio.
