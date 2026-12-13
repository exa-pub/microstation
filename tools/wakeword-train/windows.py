#!/usr/bin/env python3
"""Training windows from the synthetic clips (positives and confusables).

Each window is 2.0 s of device features (100 frames) cut from a longer rendered scene: optional
preceding / following speech, a room response, background at a random SNR, microphone colouring,
level, clipping, DC and rumble (see augment.py). Stored with each window: the phrase timing
(t_end, t0: seconds into the window; nan for confusables) and the labels per network step
(40 ms): 1 = the phrase has just ended (20..260 ms ago), 0 = negative, -1 = not scored.

--warp lo,hi,p resamples a share p of the clips by lo..hi (pitch, formants and tempo together:
another vocal tract); the default 0.92,1.08,0.5 is a mild speed drift.

usage: windows.py [--tag r0] [--seed 0] [--pos-passes 6] [--conf-passes 3] [--warp 0.92,1.08,0.5]
                  [--rows train|train3] [--splits val,train] [--workers 7]
output: $WAKEWORD_DATA/feat/win_{train,val}_<tag>.npz
"""
import argparse
import glob
import json
import multiprocessing as mp
import os
import sys
import time

import numpy as np
import soundfile as sf

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import augment as A  # noqa: E402
import device  # noqa: E402
import phrases  # noqa: E402
from common import DATA, FEAT, RAW, SR  # noqa: E402

WIN_S = 2.0
WIN_FRAMES = 100
STEPS = 50

# Validation voices: taken out of the training split (they are not part of the test set either).
VAL_SPEAKERS = {"en_US-libritts_r-medium": 760, "en_GB-vctk-medium": 88}
VAL_MODELS = {"en_US-sam-medium", "en_GB-jenny_dioco-medium"}


def is_val(row):
    lo = VAL_SPEAKERS.get(row["model"])
    return row["model"] in VAL_MODELS or (lo is not None and row["speaker"] is not None and row["speaker"] >= lo)


def load_rows(split):
    rows = []
    for j in sorted(glob.glob(os.path.join(DATA, "tts_out", "*", f"*.{split}.*.jsonl"))):
        rows += [json.loads(line) for line in open(j)]
    return rows


def read_clip(row):
    x, _ = sf.read(os.path.join(DATA, "tts_out", row["shard"]), start=row["offset"], frames=row["n"], dtype="float32")
    return x


def labels_for(t_end):
    """Per-step labels for a phrase ending at t_end seconds into the window."""
    tau = (np.arange(STEPS) + 1) * 0.04
    y = np.zeros(STEPS, dtype=np.int8)
    y[(tau >= t_end - 0.12) & (tau <= t_end + 0.50)] = -1
    y[(tau >= t_end + 0.02) & (tau <= t_end + 0.26)] = 1
    return y


class Scene:
    """Shared by training windows and the evaluation: renders one clip into a noisy room."""

    def __init__(self, split):
        self.split = split
        self.bank = A.NoiseBank(split)
        self.rirs = A.mit_rirs(split) + A.simulated_rirs(split)
        sub = "dev-clean" if split == "train" else "test-other"
        self.speech = sorted(glob.glob(os.path.join(RAW, "librispeech", sub, "*", "*", "*.flac")))

    def snippet(self, rng, seconds):
        f = self.speech[rng.integers(len(self.speech))]
        info = sf.info(f)
        n = int(seconds * SR)
        start = int(rng.integers(0, max(1, info.frames - n)))
        x, _ = sf.read(f, start=start, frames=n, dtype="float32")
        return x

    WARP = (0.92, 1.08, 0.5)  # speed drift (lo, hi, share of the clips); windows.py --warp

    def render(self, row, rng, snr_db=None, rir=None, level_db=None, noise_kind=None, extras=True, clean=False, ctx=None, u_hi=1.95, speed=True):
        """-> (pcm int16 of context + 2 s, t_end in the window or None, info dict)"""
        x = read_clip(row)
        t0, t1 = row.get("t0"), row.get("t1")
        if speed and rng.random() < self.WARP[2] and not clean:
            f = rng.uniform(self.WARP[0], self.WARP[1])
            x = A.speed(x, f)
            if t1 is not None:
                t0, t1 = t0 / f, t1 / f
        dur = len(x) / SR
        ctx = rng.uniform(0.3, 1.5) if ctx is None else ctx
        total = int((ctx + WIN_S) * SR)
        is_phrase = row["cat"] in ("pos", "tol") and t1 is not None
        if is_phrase:
            lo = (t1 - t0) + 0.12
            u = rng.uniform(lo, u_hi) if lo < u_hi else u_hi
            anchor = t1
            a0, a1 = t0, t1
        else:
            # a negative: anywhere, as long as a good part of it is inside the window
            hi = min(WIN_S, u_hi + 0.05)
            u = rng.uniform(min(0.5, dur), hi) if dur < hi else rng.uniform(hi, dur)
            anchor = dur if dur < hi else u
            if dur >= hi:
                u = hi
            a0, a1 = 0.0, dur
        main = np.zeros(total, dtype=np.float32)
        p = int((ctx + u - anchor) * SR)
        s0, s1 = max(0, p), min(total, p + len(x))
        if s1 > s0:
            main[s0:s1] = x[s0 - p : s1 - p]
        extra = np.zeros(total, dtype=np.float32)
        ph0, ph1 = p + int(a0 * SR), p + int(a1 * SR)  # phrase (or clip) bounds in the buffer
        if extras and not clean:
            if not row.get("lead") and rng.random() < 0.25 and ph0 > SR // 2:
                sn = self.snippet(rng, rng.uniform(0.5, 2.5))
                end = ph0 - int(rng.uniform(0.15, 1.0) * SR)
                b = end - len(sn)
                if end > 0:
                    sn = sn[max(0, -b) :]
                    extra[max(0, b) : end] += sn * 10 ** (rng.uniform(-12, 3) / 20)
            if not row.get("cont") and rng.random() < 0.3:
                sn = self.snippet(rng, rng.uniform(0.5, 2.5))
                b = ph1 + int(rng.uniform(0.0, 0.6) * SR)
                if b < total:
                    sn = sn[: total - b]
                    extra[b : b + len(sn)] += sn * 10 ** (rng.uniform(-12, 3) / 20)
        info = dict(snr=None, dist=None, noise=None, ctx=ctx, a0=ph0 / SR, a1=ph1 / SR)
        if clean:
            h = None
        elif rir is not None:
            h = rir
        else:
            h = self.rirs[rng.integers(len(self.rirs))] if rng.random() < 0.7 else None
        if h is not None:
            main = A.apply_rir(main, h["h"])
            info["dist"] = h["dist"]
            if extra.any():
                h2 = h if rng.random() < 0.5 else self.rirs[rng.integers(len(self.rirs))]
                extra = A.apply_rir(extra, h2["h"])
        seg = main[max(0, ph0) : max(ph0 + 1, min(total, ph1 + SR // 4))]
        ref = A.active_rms(seg) if len(seg) > 640 else A.active_rms(main)
        mix = main + extra * (ref / max(A.active_rms(x), 1e-6))
        if not clean and (snr_db is not None or rng.random() < 0.85):
            # Single-phoneme neighbours are only told apart when they are audible: they are not
            # trained below 5 dB, where they would teach the network to distrust the phrase itself.
            lo = 5.0 if row["key"].startswith(("sub:", "ins:")) else -3.0
            snr = rng.uniform(lo, 30.0) if snr_db is None else snr_db
            noise, kind = self.bank.sample(rng, total, noise_kind)
            mix = A.mix_at_snr(mix, noise, snr, ref)
            info.update(snr=snr, noise=kind)
        if clean:
            # close talk in a silent room: speech at -26 dBFS over the microphone's own noise (45 dB below)
            y = mix / max(ref, 1e-6) * 10 ** (-26 / 20) + 10 ** (-71 / 20) * rng.standard_normal(len(mix)).astype(np.float32)
            pcm = np.clip(np.round(y * 32767.0), -32768, 32767).astype(np.int16)
        else:
            pcm = A.finish(mix, rng, level_db=level_db, ref_rms=ref)
        t_end = (u if is_phrase else None)
        return pcm, t_end, info


_scene = None
_rows = None


def _init(split_rows, warp):
    global _scene, _rows
    Scene.WARP = warp
    _scene = Scene("train")
    _rows = split_rows
    device.lib()


def work(task):
    seed, idxs = task
    rng = np.random.default_rng(seed)
    X = np.zeros((len(idxs), WIN_FRAMES, 32), dtype=np.int8)
    Y = np.zeros((len(idxs), STEPS), dtype=np.int8)
    t_end = np.full(len(idxs), np.nan, dtype=np.float32)
    t0 = np.full(len(idxs), np.nan, dtype=np.float32)
    snr = np.full(len(idxs), np.nan, dtype=np.float32)
    for n, i in enumerate(idxs):
        row = _rows[i]
        pcm, te, info = _scene.render(row, rng)
        X[n] = device.features(pcm)[-WIN_FRAMES:]
        if info["snr"] is not None:
            snr[n] = info["snr"]
        if te is not None:
            t_end[n] = te
            t0[n] = te - (info["a1"] - info["a0"])
        if row["cat"] == "pos":
            Y[n] = labels_for(te)
    return idxs, X, Y, t_end, t0, snr


def generate(rows, passes, workers, seed, name, warp):
    order = []
    for p in range(max(passes.values())):
        order += [i for i, r in enumerate(rows) if passes.get(r["cat"], 0) > p]
    rng = np.random.default_rng(seed)
    order = rng.permutation(order)
    tasks = [(int(seed * 1_000_003 + k), order[k : k + 256].tolist()) for k in range(0, len(order), 256)]
    n = len(order)
    X = np.zeros((n, WIN_FRAMES, 32), dtype=np.int8)
    Y = np.zeros((n, STEPS), dtype=np.int8)
    src = np.zeros(n, dtype=np.int32)
    t_end, t0, snr = (np.zeros(n, dtype=np.float32) for _ in range(3))
    started = time.time()
    at = 0
    with mp.Pool(workers, initializer=_init, initargs=(rows, warp)) as pool:
        for k, (idxs, x, y, te, ts, sn) in enumerate(pool.imap(work, tasks)):
            b = at + len(idxs)
            X[at:b], Y[at:b], src[at:b], t_end[at:b], t0[at:b], snr[at:b] = x, y, idxs, te, ts, sn
            at = b
            if k % 50 == 0:
                print(f"{name}: {at}/{n} windows, {time.time() - started:.0f}s", flush=True)
    cats = np.array([dict(pos=0, conf=1, sent=2, tol=3)[rows[i]["cat"]] for i in src], dtype=np.int8)
    keys = sorted(set(r["key"] for r in rows))
    kidx = {k: i for i, k in enumerate(keys)}
    key = np.array([kidx[rows[i]["key"]] for i in src], dtype=np.int32)
    os.makedirs(FEAT, exist_ok=True)
    np.savez(os.path.join(FEAT, name + ".npz"), X=X, Y=Y, cat=cats, key=key, keys=np.array(keys), src=src, snr=snr, t_end=t_end, t0=t0)
    print(f"saved {name}: {n} windows ({(cats == 0).sum()} pos, {(cats == 1).sum()} conf)", flush=True)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--tag", default="r0")
    ap.add_argument("--seed", type=int, default=0)
    ap.add_argument("--pos-passes", type=int, default=6)
    ap.add_argument("--conf-passes", type=int, default=3)
    ap.add_argument("--warp", default="0.92,1.08,0.5")
    ap.add_argument("--rows", default="train", help="train (tts.py) or train3 (tts.py --accent: training only, no validation part)")
    ap.add_argument("--splits", default="val,train")
    ap.add_argument("--workers", type=int, default=7)
    a = ap.parse_args()
    warp = tuple(float(v) for v in a.warp.split(","))
    rows = [r for r in load_rows(a.rows) if r["cat"] in ("pos", "conf")]
    if a.rows != "train":
        rows = [r for r in rows if phrases.native(r["ph"])]  # no readings with English-only phonemes
        generate(rows, dict(pos=a.pos_passes, conf=a.conf_passes), a.workers, a.seed, f"win_train_{a.tag}", warp)
        return
    train = [r for r in rows if not is_val(r)]
    val = [r for r in rows if is_val(r)]
    print(len(train), "train clips,", len(val), "validation clips", flush=True)
    if "val" in a.splits:
        generate(val, dict(pos=3, conf=2), a.workers, a.seed + 77, f"win_val_{a.tag}", warp)
    if "train" in a.splits:
        generate(train, dict(pos=a.pos_passes, conf=a.conf_passes), a.workers, a.seed, f"win_train_{a.tag}", warp)


if __name__ == "__main__":
    main()
