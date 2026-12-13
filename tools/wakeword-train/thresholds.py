#!/usr/bin/env python3
"""The three presets of a model, chosen on audio that is neither training nor test data, and
written into the container header (bytes 12..15; the checksum covers the payload only).

The audio: the validation tails of the recorded negative streams (the last 10 % of each, about
25 h; never trained on, never mined) plus about 40 h of unseen YouTube audio in English and
Russian (YODAS, espnet/yodas1.1 on Hugging Face: talks, vlogs, lessons, interviews with music
and noise; `thresholds.py fetch` streams it and keeps only the features, without room, noise or
level change). The synthetic sentences ("tts_sent") do not count: being deliberately adversarial,
they would dictate the presets.

  relaxed  lowest threshold with at most 0.5  false accepts per hour on that audio
           (meant for use with a second check, e.g. cloud speech-to-text)
  default  ...                          0.1
  strict   ...                          0.03

The held-out test audio is not consulted; evaluate.py reports the rates there.

usage: thresholds.py fetch [--set en000:2,ru000:2]
       thresholds.py models/m_r3.wwm [--dry]
"""
import argparse
import io
import json
import multiprocessing as mp
import os
import sys
import tarfile
import urllib.request

import numpy as np
import soundfile as sf

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import device  # noqa: E402
import train as T  # noqa: E402
from common import FEAT, SR, fires, smooth_scores  # noqa: E402

TARGETS = (0.5, 0.1, 0.03)
UNSEEN = ("en000", "ru000")
YODAS = "https://huggingface.co/datasets/espnet/yodas1.1/resolve/main/data/{set}/audio/{idx:08d}.tar.gz"


# ----------------------------------------------------------------------------------------------
# fetch: the unseen audio as features
# ----------------------------------------------------------------------------------------------
def _features(blobs):
    parts = []
    for b in blobs:
        try:
            x, sr = sf.read(io.BytesIO(b), dtype="int16")
        except Exception:
            continue
        if sr == SR and x.ndim == 1:
            parts.append(x)
    if not parts or sum(len(p) for p in parts) < 2 * SR:
        return None
    pcm = np.concatenate(parts)
    return device.features(pcm), len(pcm) / SR


def _stretches(url, seg_s=60.0):
    """Lists of WAV blobs: consecutive caption segments of one video, about seg_s long."""
    tf = tarfile.open(fileobj=urllib.request.urlopen(url, timeout=120), mode="r|*")
    acc, dur, vid = [], 0.0, None
    for m in tf:
        if not m.isfile() or not m.name.endswith(".wav"):
            continue
        v = os.path.basename(m.name)[:11]
        data = tf.extractfile(m).read()
        if (v != vid and acc) or dur >= seg_s:
            yield acc
            acc, dur = [], 0.0
        vid = v
        acc.append(data)
        dur += max(0.0, (len(data) - 44) / 2 / SR)
    if acc:
        yield acc


def fetch(sets, workers=3):
    os.makedirs(FEAT, exist_ok=True)
    with mp.Pool(workers) as pool:
        for spec in sets.split(","):
            name, n = spec.split(":")
            feats, hours = [], 0.0
            for idx in range(int(n)):
                url = YODAS.format(set=name, idx=idx)
                try:
                    for res in pool.imap(_features, _stretches(url), chunksize=4):
                        if res is not None:
                            feats.append(res[0])
                            hours += res[1] / 3600
                except Exception as e:  # a broken shard: keep what we have
                    print("shard failed:", url, repr(e), flush=True)
                print(f"{name} shard {idx}: {hours:.1f} h so far", flush=True)
            np.save(os.path.join(FEAT, f"unseen_{name}.npy"), np.concatenate(feats))
            json.dump(dict(hours=hours, lens=[len(x) for x in feats]), open(os.path.join(FEAT, f"unseen_{name}.json"), "w"))


# ----------------------------------------------------------------------------------------------
# choose
# ----------------------------------------------------------------------------------------------
def traces(M, smooth, arr, bounds):
    """Per-frame smoothed scores of the device network over [start, end) ranges of a stream."""
    return [np.repeat(smooth_scores(M.run(np.ascontiguousarray(arr[a:b])), smooth), 2) for a, b in bounds]


def choose(path, dry):
    blob = bytearray(open(path, "rb").read())
    M = device.Model(bytes(blob))
    smooth = blob[15]
    rec = []
    negs = T.NegStreams()
    for name, arr, (starts, ends) in zip(negs.names, negs.arr, negs.segs):
        if name != "tts_sent":
            cut = int(len(starts) * (1 - T.VAL_TAIL))
            rec += traces(M, smooth, arr, zip(starts[cut:], ends[cut:]))
    val_h = sum(len(p) for p in rec) / 50 / 3600
    for name in UNSEEN:
        if os.path.exists(os.path.join(FEAT, f"unseen_{name}.json")):
            b = np.cumsum([0] + json.load(open(os.path.join(FEAT, f"unseen_{name}.json")))["lens"])
            rec += traces(M, smooth, np.load(os.path.join(FEAT, f"unseen_{name}.npy"), mmap_mode="r"), zip(b[:-1], b[1:]))
    sc = np.concatenate(rec)
    lens = [len(p) for p in rec]
    hours = len(sc) / 50 / 3600
    # for information: detection on the validation voices' windows (all SNRs)
    val = np.load(os.path.join(FEAT, "win_val_r0.npz"))
    pbest = []
    for x, y in zip(val["X"][val["cat"] == 0], val["Y"][val["cat"] == 0]):
        s = smooth_scores(M.run(x), smooth)
        idx = np.nonzero(y == 1)[0]
        pbest.append(int(s[idx[0] : idx[0] + 13].max()) if len(idx) else 0)
    pbest = np.array(pbest)
    table = [(t, len(fires(sc, t, seg_lens=lens)) / hours, float((pbest >= t).mean())) for t in range(40, 256, 2)]
    chosen = []
    for target in TARGETS:
        ok = [t for t, fa, _ in table if fa <= target]
        chosen.append(min(ok) if ok else 252)
    for i in (1, 2):
        chosen[i] = max(chosen[i], chosen[i - 1] + 4)
    chosen = [min(c, 252) for c in chosen]
    print(f"audio: {val_h:.1f} h validation tails + {hours - val_h:.1f} h unseen = {hours:.1f} h; validation positives: {len(pbest)} windows")
    print("thr  FA/h    detected (validation windows)")
    for t, fa, det in table[::4]:
        print(f"{t:3d}  {fa:6.2f}  {det:.3f}")
    print("chosen relaxed/default/strict:", chosen)
    if not dry:
        blob[12:16] = bytes(chosen + [smooth])
        open(path, "wb").write(blob)
        json.dump(dict(thresholds=chosen, smooth=int(smooth), hours=hours, targets=TARGETS, table=table), open(path.replace(".wwm", ".thr.json"), "w"))


def main():
    if len(sys.argv) > 1 and sys.argv[1] == "fetch":
        ap = argparse.ArgumentParser(prog="thresholds.py fetch")
        ap.add_argument("--set", default="en000:2,ru000:2", help="YODAS subset:number of shards, comma separated")
        ap.add_argument("--workers", type=int, default=3)
        a = ap.parse_args(sys.argv[2:])
        fetch(a.set, a.workers)
        return
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("model")
    ap.add_argument("--dry", action="store_true", help="print the table, leave the container alone")
    a = ap.parse_args()
    choose(a.model, a.dry)


if __name__ == "__main__":
    main()
