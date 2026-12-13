#!/usr/bin/env python3
"""The synthetic voices and how they are split between training and the held-out test set.

A "voice" is (engine, model, speaker id). Held-out means: never used for any training or
validation sample, neither for positives nor for confusables. Two kinds of hold-out exist:

* whole engines: Kokoro (every voice) -- a different architecture and different training data
  than Piper's VITS voices;
* whole Piper models (single-speaker voices) and speaker-id ranges of the multi-speaker models.

usage: voices.py          (downloads every voice listed here into $WAKEWORD_DATA/tts; idempotent)
"""
import argparse
import json
import os
import urllib.request

from common import DATA

HF = "https://huggingface.co/rhasspy/piper-voices/resolve/main/"

# name -> (number of speakers, first held-out speaker id or None)
PIPER_MULTI = {
    "en_US-libritts_r-medium": (904, 800),  # speakers 800..903 held out (104)
    "en_GB-vctk-medium": (109, 94),  # 94..108 held out (15)
    "en_US-l2arctic-medium": (24, 20),  # non-native English; 20..23 held out
    "en_US-arctic-medium": (18, 15),
    "en_GB-aru-medium": (12, 10),
    "en_GB-semaine-medium": (4, None),
}

PIPER_SINGLE_TRAIN = [
    "en_US-amy-medium",
    "en_US-joe-medium",
    "en_US-kusal-medium",
    "en_US-hfc_female-medium",
    "en_US-john-medium",
    "en_US-norman-medium",
    "en_US-bryce-medium",
    "en_US-danny-low",
    "en_US-kathleen-low",
    "en_GB-alba-medium",
    "en_GB-northern_english_male-medium",
    "en_GB-southern_english_female-low",
    "en_US-ljspeech-medium",
    "en_US-mike-medium",
    "en_US-reza_ibrahim-medium",
    "en_US-sam-medium",
    "en_GB-jenny_dioco-medium",
]

PIPER_SINGLE_HELDOUT = [
    "en_US-lessac-medium",
    "en_US-ryan-medium",
    "en_GB-cori-medium",
    "en_US-kristin-medium",
    "en_GB-alan-medium",
    "en_US-hfc_male-medium",
]

# Russian voices: they read Cyrillic transliterations ("хей грок") and Russian near-misses.
PIPER_RU_TRAIN = ["ru_RU-denis-medium", "ru_RU-dmitri-medium", "ru_RU-irina-medium"]
PIPER_RU_HELDOUT = ["ru_RU-ruslan-medium"]

# Other languages, driven with raw phonemes ("[[ ... ]]") for accent diversity.
# name -> (speakers, first held-out id or None, language tag)
PIPER_FOREIGN = {
    # (de_DE-mls, fr_FR-mls and nl_NL-mls were tried and dropped: these audiobook voices turn a
    # two-word phoneme string into several seconds of babble.)
    "uk_UA-ukrainian_tts-medium": (3, 2, "uk"),
    "es_ES-sharvard-medium": (2, None, "es"),
    "pl_PL-darkman-medium": (1, None, "pl"),
    "it_IT-paola-medium": (1, None, "it"),
}


# Training only (tts.py --accent): voices of languages with what a Russian speaker brings to the
# phrase ([x] or [h] onset, [ej] / [ɛj], a trilled or tapped r, [o] / [ɔ], final [k]), each
# saying it through its own grapheme-to-phoneme step.
PIPER_ACCENT = [
    "pl_PL-gosia-medium", "pl_PL-mc_speech-medium", "pl_PL-bass-high",
    "cs_CZ-jirka-medium", "cs_CZ-kasandra-medium", "sk_SK-lili-medium", "sl_SI-artur-medium", "sr_RS-serbski_institut-medium",
    "bg_BG-dimitar-medium", "uk_UA-lada-medium", "uk_UA-mykyta-high", "uk_UA-oleksa-high", "uk_UA-tetiana-high", "kk_KZ-issai-high",
    "ro_RO-mihai-medium", "hu_HU-anna-medium", "hu_HU-berta-medium", "hu_HU-imre-medium", "fi_FI-harri-medium", "tr_TR-dfki-medium",
    "el_GR-rapunzelina-medium", "ka_GE-natia-medium", "lv_LV-aivars-medium", "is_IS-bui-medium", "is_IS-salka-medium",
    "is_IS-steinn-medium", "is_IS-ugla-medium", "es_ES-davefx-medium", "es_MX-ald-medium", "es_MX-claude-high", "es_AR-daniela-high",
    "ca_ES-upc_ona-medium", "it_IT-serena-medium",
]


def piper_voice_names():
    return (
        list(PIPER_MULTI)
        + PIPER_SINGLE_TRAIN
        + PIPER_SINGLE_HELDOUT
        + PIPER_RU_TRAIN
        + PIPER_RU_HELDOUT
        + list(PIPER_FOREIGN)
        + PIPER_ACCENT
    )

# Kokoro v1.0: the whole engine is held out (test only).
KOKORO_VOICES = [
    "af_alloy", "af_aoede", "af_bella", "af_heart", "af_jessica", "af_kore", "af_nicole", "af_nova", "af_river",
    "af_sarah", "af_sky", "am_adam", "am_echo", "am_eric", "am_fenrir", "am_liam", "am_michael", "am_onyx", "am_puck",
    "am_santa", "bf_alice", "bf_emma", "bf_isabella", "bf_lily", "bm_daniel", "bm_fable", "bm_george", "bm_lewis",
    # voices of other languages speaking the English phonemes (accent by timbre and prosody only)
    "ef_dora", "em_alex", "ff_siwis", "hf_alpha", "hf_beta", "hm_omega", "hm_psi", "if_sara", "im_nicola",
    "jf_alpha", "jm_kumo", "pf_dora", "pm_alex", "zf_xiaobei", "zf_xiaoni", "zm_yunjian", "zm_yunxi",
]


def fetch(url, dst):
    if os.path.exists(dst) and os.path.getsize(dst) > 0:
        return
    os.makedirs(os.path.dirname(dst), exist_ok=True)
    print("get", url, flush=True)
    urllib.request.urlretrieve(url, dst + ".part")
    os.rename(dst + ".part", dst)


def main():
    argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter).parse_args()
    pdir = os.path.join(DATA, "tts", "piper")
    cat = os.path.join(pdir, "voices.json")
    fetch(HF + "voices.json", cat)
    catalogue = json.load(open(cat))
    for name in piper_voice_names():
        for path in catalogue[name]["files"]:
            if path.endswith((".onnx", ".onnx.json")):
                fetch(HF + path, os.path.join(pdir, os.path.basename(path)))
    kdir = os.path.join(DATA, "tts", "kokoro")
    base = "https://github.com/thewh1teagle/kokoro-onnx/releases/download/model-files-v1.0/"
    fetch(base + "kokoro-v1.0.onnx", os.path.join(kdir, "kokoro-v1.0.onnx"))
    fetch(base + "voices-v1.0.bin", os.path.join(kdir, "voices-v1.0.bin"))


if __name__ == "__main__":
    main()
