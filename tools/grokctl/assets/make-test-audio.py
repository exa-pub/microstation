#!/usr/bin/env python3
"""Writes the two synthetic test recordings next to this script (16 kHz, mono, 16-bit WAV):

  dictation-16k.wav   "The quick brown fox jumps over the lazy dog."  (`grokctl live stt`)
  question-16k.wav    "What is two plus two? Answer in one short sentence."  (`grokctl live call`)

Both are spoken by the Kokoro v1.0 speech synthesiser (Apache-2.0; https://github.com/hexgrad/kokoro,
ONNX build https://github.com/thewh1teagle/kokoro-onnx): no human voice is recorded. The tests of
crates/audiokit (`aec`) and crates/station (`echo`) and the firmware's bring-up build also use
them, and those tests rely on the timing below (where each phrase starts and ends, the pause
between the question's two sentences), so each phrase is fitted into its slot; the voices are
ones with which those tests keep the margins they had.

usage: make-test-audio.py KOKORO_ONNX VOICES_BIN
       (pip install kokoro-onnx scipy; model files: kokoro-v1.0.int8.onnx, voices-v1.0.bin)
"""
import os
import sys
import wave

import numpy as np
from kokoro_onnx import Kokoro
from scipy.signal import resample_poly

RATE = 16_000
# file, voice, total seconds, [(text, start s, end s)]
CLIPS = [
    ("dictation-16k.wav", "bm_daniel", 3.79, [("The quick brown fox jumps over the lazy dog.", 0.39, 3.28)]),
    ("question-16k.wav", "am_michael", 4.85, [("What is two plus two?", 0.51, 1.70),
                                            ("Answer in one short sentence.", 2.30, 4.29)]),
]
PEAK = 0.7  # of full scale


def speech(tts, text, voice, speed):
    """The phrase at 16 kHz, without the silence around it."""
    samples, rate = tts.create(text, voice=voice, speed=speed, lang="en-us")
    x = resample_poly(np.asarray(samples, dtype=np.float64), RATE, rate)
    loud = np.flatnonzero(np.abs(x) > 0.02 * np.max(np.abs(x)))
    return x[loud[0]:loud[-1] + 1]


def fitted(tts, text, voice, seconds):
    """The phrase spoken at the speed that makes it last `seconds` (two passes)."""
    speed = 1.0
    for _ in range(2):
        x = speech(tts, text, voice, speed)
        speed = min(max(speed * len(x) / (seconds * RATE), 0.6), 1.6)
    x = speech(tts, text, voice, speed)
    return x[: int(seconds * RATE)]


def main():
    model, voices = sys.argv[1:3]
    tts = Kokoro(model, voices)
    here = os.path.dirname(os.path.abspath(__file__))
    for name, voice, total, phrases in CLIPS:
        out = np.zeros(int(total * RATE))
        for text, start, end in phrases:
            x = fitted(tts, text, voice, end - start)
            at = int(start * RATE)
            out[at:at + len(x)] = x
        out = np.round(out * (PEAK * 32767 / np.max(np.abs(out)))).astype("<i2")
        with wave.open(os.path.join(here, name), "wb") as w:
            w.setnchannels(1)
            w.setsampwidth(2)
            w.setframerate(RATE)
            w.writeframes(out.tobytes())
        print(f"{name}: {total:.2f} s, voice {voice}")


if __name__ == "__main__":
    main()
