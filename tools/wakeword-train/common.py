"""Paths, audio packs and the detector's decision rule, shared by every step.

Data lives in $WAKEWORD_DATA (default <repo>/.target/wakeword-data): downloads, synthetic speech,
features, checkpoints, evaluation results. Nothing there is committed.
"""
import json
import os
from math import gcd

import numpy as np
import soundfile as sf

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.normpath(os.path.join(HERE, "..", ".."))
DATA = os.environ.get("WAKEWORD_DATA", os.path.join(REPO, ".target", "wakeword-data"))
RAW = os.path.join(DATA, "raw")
FEAT = os.path.join(DATA, "feat")
MODELS = os.path.join(DATA, "models")
PACKS = os.path.join(DATA, "packs")
CRATE = os.path.join(REPO, "crates", "wakeword")
SR = 16000


# ----------------------------------------------------------------------------------------------
# Audio packs: many clips in one 16 kHz mono FLAC file plus a JSONL index, with random access.
# ----------------------------------------------------------------------------------------------
def to_mono16k(x, sr):
    """float array (n,) or (n, ch) at `sr` -> float32 mono at 16 kHz."""
    x = np.asarray(x, dtype=np.float32)
    if x.ndim == 2:
        x = x.mean(axis=1)
    if sr != SR:
        from scipy.signal import resample_poly

        g = gcd(SR, sr)
        x = resample_poly(x, SR // g, sr // g).astype(np.float32)
    return x


def to_pcm(x):
    return np.clip(np.round(x * 32767.0), -32768, 32767).astype(np.int16)


class PackWriter:
    def __init__(self, name):
        os.makedirs(PACKS, exist_ok=True)
        self.name = name
        self.path = os.path.join(PACKS, name)
        self.f = sf.SoundFile(self.path + ".flac.part", "w", SR, 1, format="FLAC", subtype="PCM_16")
        self.rows = []
        self.pos = 0

    def add(self, pcm, **meta):
        pcm = np.asarray(pcm, dtype=np.int16)
        self.f.write(pcm)
        self.rows.append(dict(offset=self.pos, n=len(pcm), **meta))
        self.pos += len(pcm)

    def close(self):
        self.f.close()
        os.replace(self.path + ".flac.part", self.path + ".flac")
        with open(self.path + ".jsonl", "w") as jf:
            for r in self.rows:
                jf.write(json.dumps(r, ensure_ascii=False) + "\n")
        return self.pos / SR / 3600.0


class Pack:
    def __init__(self, name):
        self.name = name
        self.path = os.path.join(PACKS, name)
        self.rows = [json.loads(line) for line in open(self.path + ".jsonl")]
        self._f = None
        self.total = sum(r["n"] for r in self.rows)

    def read_range(self, offset, n):
        if self._f is None:
            self._f = sf.SoundFile(self.path + ".flac")
        self._f.seek(offset)
        return self._f.read(n, dtype="int16")

    def read(self, i):
        r = self.rows[i]
        return self.read_range(r["offset"], r["n"])


def pack_exists(name):
    return os.path.exists(os.path.join(PACKS, name + ".jsonl"))


# ----------------------------------------------------------------------------------------------
# The detector's decision rule on score traces (`Detector::on_logit` in crates/wakeword), used to
# sweep thresholds over traces that the device code produced.
# ----------------------------------------------------------------------------------------------
def smooth_scores(logits, smooth):
    """int8 logits per step -> the detector's smoothed score per step (u8)."""
    import ref

    p = ref.sigmoid_u8(logits).astype(np.int64)
    out = np.zeros(len(p), dtype=np.int64)
    for k in range(smooth):
        out[k:] += p[: len(p) - k]
    return ((out + smooth // 2) // smooth).astype(np.uint8)


def fires(scores, thr, refractory=75, seg_lens=None):
    """Indices (frames) at which the detector would fire on a per-frame score trace.
    `seg_lens`: lengths of independent recordings concatenated in `scores` (state resets)."""
    scores = np.asarray(scores)
    out = []
    bounds = np.cumsum([0] + list(seg_lens)) if seg_lens is not None else np.array([0, len(scores)])
    cand = np.nonzero(scores >= thr)[0]
    if len(cand) == 0:
        return np.array([], dtype=np.int64)
    low = scores < (thr // 2)
    lowcum = np.concatenate([[0], np.cumsum(low)])
    seg_of = np.searchsorted(bounds, cand, side="right") - 1
    last_fire = -10**9
    last_seg = -1
    for i, s in zip(cand.tolist(), seg_of.tolist()):
        if s != last_seg:
            last_seg, last_fire, armed = s, -10**9, True
        else:
            # re-armed if any frame since the last fire dropped below thr/2
            armed = (lowcum[i] - lowcum[last_fire + 1]) > 0 if last_fire >= 0 else True
        if armed and i - last_fire >= refractory:
            out.append(i)
            last_fire = i
    return np.array(out, dtype=np.int64)


def fa_per_hour(scores, thr, seg_lens=None, refractory=75):
    return len(fires(scores, thr, refractory, seg_lens)) / (len(scores) / 50 / 3600)
