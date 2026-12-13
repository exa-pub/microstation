#!/usr/bin/env python3
"""Between training rounds: mine hard negatives.

Runs an exported model (the int8 device network, through the FFI) over the TRAINING part of all
negative feature streams and records every place where the smoothed score exceeds a low
threshold. The next training round samples a share of its negative windows around those places
(train.py / finetune.py --hard). The validation tail of each stream is not touched.

A checkpoint (.pt) is exported first (model.export_checkpoint).

usage: mine.py models/m_r0.wwm|ckpt.pt [--thr 48] [--out feat/hard_m_r0.npz] [--max-per-stream 20000]
"""
import argparse
import os
import sys
from concurrent.futures import ThreadPoolExecutor

import numpy as np

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import device  # noqa: E402
import train as T  # noqa: E402
from common import FEAT, smooth_scores  # noqa: E402


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("model")
    ap.add_argument("--thr", type=int, default=48)
    ap.add_argument("--out", default="")
    ap.add_argument("--max-per-stream", type=int, default=20000)
    a = ap.parse_args()
    if a.model.endswith(".pt"):
        import torch

        import model

        blob = model.export_checkpoint(torch.load(a.model, weights_only=False))
    else:
        blob = open(a.model, "rb").read()
    M = device.Model(blob)
    smooth = blob[15]
    negs = T.NegStreams()
    names, frames, scores = [], [], []
    for name, arr, (starts, ends) in zip(negs.names, negs.arr, negs.segs):
        cut = int(len(starts) * (1 - T.VAL_TAIL))
        segs = list(zip(starts[:cut].tolist(), ends[:cut].tolist()))

        def run(seg):
            s0, s1 = seg
            sc = smooth_scores(M.run(np.ascontiguousarray(arr[s0:s1])), smooth)
            # one entry per excursion above the threshold: its peak
            hot = np.nonzero(sc >= a.thr)[0]
            out = []
            if len(hot):
                groups = np.split(hot, np.nonzero(np.diff(hot) > 12)[0] + 1)
                for g in groups:
                    p = g[np.argmax(sc[g])]
                    out.append((s0 + 2 * int(p) + 1, int(sc[p])))
            return out

        with ThreadPoolExecutor(6) as ex:
            found = [x for r in ex.map(run, segs) for x in r]
        hours = sum(e - s for s, e in segs) / 50 / 3600
        found.sort(key=lambda x: -x[1])
        n_def = sum(1 for _, s in found if s >= 128)
        print(f"{name:20s} {hours:6.1f} h: {len(found):6d} excursions >= {a.thr} ({len(found) / max(hours, 1e-9):7.1f}/h), {n_def} >= 128 ({n_def / max(hours, 1e-9):.2f}/h)", flush=True)
        for f, s in found[: a.max_per_stream]:
            names.append(name)
            frames.append(f)
            scores.append(s)
    out = a.out or os.path.join(FEAT, "hard_" + os.path.splitext(os.path.basename(a.model))[0] + ".npz")
    np.savez(out, name=np.array(names), frame=np.array(frames), score=np.array(scores))
    print("saved", out, len(names), "hard negatives")


if __name__ == "__main__":
    main()
