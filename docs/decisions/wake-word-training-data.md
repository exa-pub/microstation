# Wake-word training data (notice)

## Context

The "Hey Grok" models (`crates/wakeword/models/*.wwm`) are our own weights, trained by
`tools/wakeword-train` on synthetic speech and public corpora. No recording of a real person
saying the phrase was used. Some sources allow only non-commercial use.

## Sources

| Source | Role | Licence |
| --- | --- | --- |
| Piper voices (VITS; libritts_r, VCTK, ARCTIC, others) | synthetic positives, confusables | per voice's dataset |
| Piper `en_US-l2arctic-medium` (**L2-ARCTIC**) | non-native voices | **CC BY-NC 4.0** |
| LibriSpeech, MUSAN, FLEURS (ru), AMI | speech, music, noise negatives | CC BY 4.0 |
| DEMAND | background noise | CC BY-SA 3.0 |
| **ESC-50** | sound-event negatives | **CC BY-NC 3.0** |
| **GTZAN** | music negatives | **no clear licence** |
| MIT reverberation survey, simulated rooms | room responses | survey's terms; ours |

Evaluation and preset choice only, never training: Kokoro TTS (Apache-2.0), YODAS (CC BY).

## Decision

The models ship as they are, with this notice. Credits: [THIRD_PARTY.md](../../THIRD_PARTY.md).

## Consequences

- Whether weights inherit their data's terms is unsettled; the project makes no claim, and the
  code licence lifts no condition of the data.
- Personal, non-commercial use is within every source's terms.
- For commercial distribution, retrain without ESC-50, GTZAN and the L2-ARCTIC voice
  (`download.sh`, `pack.py`, `negatives.py`, `augment.py`, `voices.py`), then rerun `run.sh`.
  Not done; its accuracy is unmeasured.
