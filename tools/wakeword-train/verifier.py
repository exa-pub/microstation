#!/usr/bin/env python3
"""The second-stage verifier (crates/wakeword `Verifier`, experimental): trained on what the first
stage lets through, against the round-2 `m` model; not retrained for round 3.

  data       runs stage 1 (the device code) over the training windows and the negative streams
             and cuts the 96 feature frames (1.92 s) that end up to 4 frames after each place
             where its score reaches a LOW threshold (64; the deployed stage-1 threshold is
             higher). Positives that stage 1 misses are kept, aligned by their label; mined
             near-accepts (mine.py) are extra negatives.
             -> feat2/verif_{train,val}.npz: X int8 [N,96,32], y, grp (0 positive, 1 confusable
             accepted by stage 1, 2 stage-1 accept on negative audio, 3 mined near-accept), key
  train      one decision per window (the logit after the last frame); the stage-1 network
             family, wider and deeper, float then quantisation-aware -> models/verify_<size>_<tag>
  calibrate  on validation data: the stage-1 threshold t1 it sits behind (the highest of
             96/128/160/192 at which stage 1 alone keeps >= 97 % of its detections at 64) and the
             verifier presets with at most 0.50 / 0.20 / 0.06 false accepts per hour on recorded
             audio -> container bytes 12..15 and 25

usage: verifier.py data --model models/m_r2.wwm [--wintags r0,r1b]
       verifier.py train [--size v2] [--tag a]
       verifier.py calibrate --model models/m_r2.wwm --verifier models/verify_v2_a.wwm [--dry]
"""
import argparse
import glob
import json
import os
import sys
import time
from concurrent.futures import ThreadPoolExecutor

import numpy as np
import torch
import torch.nn.functional as F

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import device  # noqa: E402
import model as Mod  # noqa: E402
import ref  # noqa: E402
import train as T  # noqa: E402
from common import DATA, FEAT, MODELS, fires, smooth_scores  # noqa: E402

OUT = os.path.join(DATA, "feat2")
W = 96
T_LOW = 64
T_STREAM = 40


def cut(arr, end):
    """The W frames ending at index `end` (inclusive) of a [frames, 32] array, zero-padded in front."""
    a = max(0, end + 1 - W)
    x = np.asarray(arr[a : end + 1])
    if len(x) < W:
        x = np.concatenate([np.zeros((W - len(x), 32), dtype=np.int8), x])
    return x


def from_windows(M, path, rng, max_pos=None):
    z = np.load(path)
    X, Y, cat, key, keys = z["X"], z["Y"], z["cat"], z["key"], z["keys"]

    def one(i):
        s = smooth_scores(M.run(X[i]), 2)
        if cat[i] == 0:
            idx = np.nonzero(Y[i] == 1)[0]
            if len(idx) == 0:
                return None
            lo = max(0, idx[0] - 3)
            hot = np.nonzero(s[lo:] >= T_LOW)[0]
            step = lo + hot[0] if len(hot) else min(idx[0] + 2, 49)
            fired = len(hot) > 0
        else:
            hot = np.nonzero(s >= T_LOW)[0]
            if len(hot):
                step, fired = hot[0], True
            elif s.max() >= 24:
                step, fired = int(np.argmax(s)), False
            else:
                return None
        return i, int(step), fired

    with ThreadPoolExecutor(6) as ex:
        res = [r for r in ex.map(one, range(len(X))) if r is not None]
    xs, ys, ks, fired = [], [], [], []
    for i, step, f in res:
        end = min(2 * step + 1 + int(rng.integers(0, 5)), X.shape[1] - 1)
        xs.append(cut(X[i], end))
        ys.append(1 if cat[i] == 0 else 0)
        ks.append(str(keys[key[i]]))
        fired.append(f)
    return np.stack(xs), np.array(ys, dtype=np.int8), np.array(ks), np.array(fired)


def from_streams(M, val):
    negs = T.NegStreams()
    xs, names = [], []
    for name, arr, (starts, ends) in zip(negs.names, negs.arr, negs.segs):
        cutp = int(len(starts) * (1 - T.VAL_TAIL))
        segs = list(zip(starts[cutp:].tolist(), ends[cutp:].tolist())) if val else list(zip(starts[:cutp].tolist(), ends[:cutp].tolist()))

        def run(seg):
            s0, s1 = seg
            sc = smooth_scores(M.run(np.ascontiguousarray(arr[s0:s1])), 2)
            hot = np.nonzero(sc >= T_STREAM)[0]
            out = []
            if len(hot):
                for g in np.split(hot, np.nonzero(np.diff(hot) > 12)[0] + 1):
                    for j in (0, 2, 4):
                        out.append(s0 + 2 * int(g[0]) + 1 + j)
                    out.append(s0 + 2 * int(g[np.argmax(sc[g])]) + 1)
            return out

        with ThreadPoolExecutor(6) as ex:
            ends_ = [e for r in ex.map(run, segs) for e in r]
        for e in ends_:
            xs.append(cut(arr, min(e, len(arr) - 1)))
            names.append(name)
        print(f"  {name}: {len(ends_) // 4} excursions >= {T_STREAM}", flush=True)
    return np.stack(xs), np.array(names)


def from_hard(rng, cap=40000):
    negs = T.NegStreams()
    xs, names = [], []
    items = []
    for f in sorted(glob.glob(os.path.join(FEAT, "hard_*.npz"))):
        h = np.load(f, allow_pickle=True)
        items += [(str(n), int(fr)) for n, fr in zip(h["name"], h["frame"]) if str(n) in negs.names]
    for i in rng.permutation(len(items))[:cap]:
        name, fr = items[i]
        arr = negs.arr[negs.names.index(name)]
        xs.append(cut(arr, min(fr + int(rng.integers(0, 5)), len(arr) - 1)))
        names.append(name)
    return np.stack(xs), np.array(names)


def make_data(a):
    M = device.Model(open(a.model, "rb").read())
    rng = np.random.default_rng(0)
    os.makedirs(OUT, exist_ok=True)
    for split in ("val", "train"):
        tags = a.wintags.split(",")
        parts = [from_windows(M, os.path.join(FEAT, f"win_{split}_{t}.npz"), rng) for t in (tags[:1] if split == "val" else tags)]
        X = np.concatenate([p[0] for p in parts])
        y = np.concatenate([p[1] for p in parts])
        key = np.concatenate([p[2] for p in parts])
        fired = np.concatenate([p[3] for p in parts])
        grp = np.where(y == 1, 0, 1).astype(np.int8)
        print(f"{split}: windows -> {int((y == 1).sum())} positives ({100 * fired[y == 1].mean():.1f} % reached {T_LOW}), {int((y == 0).sum())} confusables ({100 * fired[y == 0].mean():.1f} % reached {T_LOW})", flush=True)
        xs, names = from_streams(M, split == "val")
        X = np.concatenate([X, xs])
        y = np.concatenate([y, np.zeros(len(xs), dtype=np.int8)])
        grp = np.concatenate([grp, np.full(len(xs), 2, dtype=np.int8)])
        key = np.concatenate([key, names])
        if split == "train":
            xh, nh = from_hard(rng)
            X = np.concatenate([X, xh])
            y = np.concatenate([y, np.zeros(len(xh), dtype=np.int8)])
            grp = np.concatenate([grp, np.full(len(xh), 3, dtype=np.int8)])
            key = np.concatenate([key, nh])
        np.savez(os.path.join(OUT, f"verif_{split}.npz"), X=X, y=y, grp=grp, key=key)
        print(f"saved verif_{split}: {len(X)} windows, by group {np.bincount(grp, minlength=4).tolist()}", flush=True)


# share of a batch and loss weight per group: positive, confusable accept, stream accept, other near-accept
SHARE = (0.40, 0.30, 0.15, 0.15)
WEIGHT = (1.0, 1.0, 3.0, 1.0)


def train(a):
    torch.set_num_threads(a.threads)
    torch.set_flush_denormal(True)
    torch.manual_seed(0)
    rng = np.random.default_rng(0)
    tr = np.load(os.path.join(OUT, "verif_train.npz"))
    X, y, grp = tr["X"], tr["y"], tr["grp"]
    va = np.load(os.path.join(OUT, "verif_val.npz"))
    Xv, yv, gv = va["X"], va["y"], va["grp"]
    idx = [np.nonzero(grp == g)[0] for g in range(4)]
    n_g = [int(a.batch * s) for s in SHARE]
    n_g[0] += a.batch - sum(n_g)
    wb = torch.from_numpy(np.concatenate([np.full(n, w, dtype=np.float32) for n, w in zip(n_g, WEIGHT)]))
    print("train groups", [len(i) for i in idx], "val groups", np.bincount(gv, minlength=4).tolist(), flush=True)
    model = Mod.Net(a.size)

    def batch():
        ii = np.concatenate([np.sort(rng.choice(i, n)) for i, n in zip(idx, n_g)])
        xb = X[ii].copy()
        # frequency masking as for stage 1
        for k in np.nonzero(rng.random(len(xb)) < 0.5)[0]:
            f0 = rng.integers(0, 28)
            xb[k, :, f0 : f0 + rng.integers(1, 5)] = 0
        return torch.from_numpy(xb), torch.from_numpy(y[ii].astype(np.float32))

    def evaluate():
        model.eval()
        out = []
        with torch.no_grad():
            for i in range(0, len(Xv), 1024):
                out.append(torch.sigmoid(model(torch.from_numpy(Xv[i : i + 1024]))[:, -1]).numpy())
        p = np.concatenate(out)
        res = []
        for target in (0.02, 0.005):  # share of stage-1 accepts on negative audio that may pass
            thr = float(np.quantile(p[gv == 2], 1 - target)) if (gv == 2).any() else 0.5
            res.append(f"pass {100 * target:.1f}% of stream accepts: det {100 * (p[gv == 0] >= thr).mean():.1f}% conf {100 * (p[gv == 1] >= thr).mean():.1f}% (thr {thr:.3f})")
        return " | ".join(res)

    def phase(name, epochs, lr):
        opt = torch.optim.AdamW(model.parameters(), lr=lr, weight_decay=1e-4)
        sched = torch.optim.lr_scheduler.OneCycleLR(opt, max_lr=lr, total_steps=epochs * a.steps, pct_start=0.15)
        for ep in range(epochs):
            model.train()
            t0, tot = time.time(), 0.0
            for _ in range(a.steps):
                xb, yb = batch()
                loss = (F.binary_cross_entropy_with_logits(model(xb)[:, -1], yb, reduction="none") * wb).sum() / wb.sum()
                opt.zero_grad()
                loss.backward()
                torch.nn.utils.clip_grad_norm_(model.parameters(), 5.0)
                opt.step()
                sched.step()
                tot += float(loss.detach())
            print(f"{name} {ep + 1}/{epochs} loss {tot / a.steps:.4f} {time.time() - t0:.0f}s {evaluate()}", flush=True)

    phase("float", a.epochs, a.lr)
    state_float = {k: v.clone() for k, v in model.state_dict().items()}
    model.eval()
    model.fold()
    phase("qat", a.qat_epochs, a.lr * 0.1)
    out = os.path.join(MODELS, f"verify_{a.size}_{a.tag}")
    torch.save(dict(float=state_float, qat=model.state_dict(), size=a.size), out + ".pt")
    model.eval()
    blob = Mod.pack(dict(model.export(thresholds=(128, 160, 200), smooth=1), candidate=128))
    open(out + ".wwm", "wb").write(blob)
    V = device.Verifier(blob)
    got = V.score(Xv[:2000])
    expect = np.array([ref.sigmoid_u8(ref.net_run(Mod.parse(blob), x)[-1:])[0] for x in Xv[:200]])
    with torch.no_grad():
        fq = torch.sigmoid(model(torch.from_numpy(Xv[:2000]))[:, -1]).numpy() * 255
    print(f"exported {out}.wwm: {len(blob)} bytes; device vs NumPy reference identical: {np.array_equal(got[:200], expect)}; "
          f"device vs fake-quant: mean |d| {np.abs(got - fq).mean():.2f} of 255", flush=True)


T1S = (96, 128, 160, 192)
TARGETS = (0.50, 0.20, 0.06)


def calibrate(a):
    M = device.Model(open(a.model, "rb").read())
    vblob = bytearray(open(a.verifier, "rb").read())
    V = device.Verifier(bytes(vblob))
    val = np.load(os.path.join(FEAT, f"win_val_{a.wintag}.npz"))
    X, Y, cat = val["X"], val["Y"], val["cat"]
    traces = [smooth_scores(M.run(x), 2) for x in X]
    negs = T.NegStreams()
    streams = []
    for name, arr, (starts, ends) in zip(negs.names, negs.arr, negs.segs):
        c = int(len(starts) * (1 - T.VAL_TAIL))
        for s0, s1 in zip(starts[c:], ends[c:]):
            streams.append((name, arr, s0, np.repeat(smooth_scores(M.run(np.ascontiguousarray(arr[s0:s1])), 2), 2)))
    hours = {k: sum(len(t) for n, _, _, t in streams if (n == "tts_sent") == k) / 50 / 3600 for k in (False, True)}
    table = {}
    for t1 in T1S:
        # positives / confusables: first crossing (for positives: from 3 steps before the label block)
        wins, kind = [], []
        for x, y, c, s in zip(X, Y, cat, traces):
            lo = 0
            if c == 0:
                idx = np.nonzero(y == 1)[0]
                if len(idx) == 0:
                    continue
                lo = max(0, idx[0] - 3)
            hot = np.nonzero(s[lo:] >= t1)[0]
            if len(hot):
                wins.append(cut(x, min(2 * (lo + hot[0]) + 1 + 2, 99)))
                kind.append(c)
        n_pos, n_conf = int((cat == 0).sum()), int((cat == 1).sum())
        sv = V.score(np.stack(wins))
        kind = np.array(kind)
        # negatives: stage-1 fires with the two-stage refractory time (0.6 s)
        nw, syn = [], []
        for name, arr, s0, tr in streams:
            for f in fires(tr, t1, refractory=30):
                nw.append(cut(arr, min(s0 + int(f) + 2, len(arr) - 1)))
                syn.append(name == "tts_sent")
        syn = np.array(syn, dtype=bool)
        sn = V.score(np.stack(nw)) if nw else np.zeros(0, np.uint8)
        rows = []
        for t2 in range(8, 256, 4):
            rows.append((t2, float((sn[~syn] >= t2).sum() / hours[False]), float((sn[syn] >= t2).sum() / hours[True]),
                         float((sv[kind == 0] >= t2).sum() / n_pos), float((sv[kind == 1] >= t2).sum() / n_conf)))
        table[t1] = dict(rows=rows, runs=float((~syn).sum() / hours[False]), det1=float((kind == 0).sum() / n_pos), conf1=float((kind == 1).sum() / n_conf))
        print(f"t1 {t1}: stage 1 alone: det {100 * table[t1]['det1']:.1f} %, confusables {100 * table[t1]['conf1']:.1f} %, {table[t1]['runs']:.1f} stage-2 runs/h on recorded audio")
        print("   t2: FA/h recorded | FA/h synthetic sentences | det % | conf %")
        for t2, fa, fs, det, conf in rows:
            if t2 in (32, 64, 96, 128, 160, 192, 224, 240, 248):
                print(f"   {t2:3d}: {fa:5.2f} | {fs:5.1f} | {100 * det:5.1f} | {100 * conf:5.1f}")
    d64 = table[T1S[0]]["det1"]
    t1 = a.t1 or max([t for t in T1S if table[t]["det1"] >= 0.97 * d64] or [T1S[0]])
    chosen = []
    for target in TARGETS:
        ok = [t2 for t2, fa, _, _, _ in table[t1]["rows"] if fa <= target] if t1 in table else []
        chosen.append(min(ok) if ok else 252)
    for i in (1, 2):
        chosen[i] = max(chosen[i], chosen[i - 1])
    print(f"validation: {hours[False]:.1f} h recorded, {hours[True]:.1f} h synthetic sentences; chosen t1 {t1}, verifier thresholds relaxed/default/strict {chosen}")
    if not a.dry:
        vblob[12:16] = bytes(chosen + [1])
        vblob[25] = t1
        open(a.verifier, "wb").write(vblob)
        json.dump(dict(t1=t1, thresholds=chosen, table={str(k): v for k, v in table.items()}), open(a.verifier.replace(".wwm", ".cal.json"), "w"))

def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = ap.add_subparsers(dest="cmd", required=True)
    p = sub.add_parser("data")
    p.add_argument("--model", required=True, help="the stage-1 container")
    p.add_argument("--wintags", default="r0,r1b")
    p = sub.add_parser("train")
    p.add_argument("--size", default="v2")
    p.add_argument("--tag", default="a")
    p.add_argument("--epochs", type=int, default=12)
    p.add_argument("--qat-epochs", type=int, default=2)
    p.add_argument("--steps", type=int, default=400)
    p.add_argument("--batch", type=int, default=256)
    p.add_argument("--lr", type=float, default=2e-3)
    p.add_argument("--threads", type=int, default=4)
    p = sub.add_parser("calibrate")
    p.add_argument("--model", required=True, help="the stage-1 container")
    p.add_argument("--verifier", required=True)
    p.add_argument("--wintag", default="r0")
    p.add_argument("--t1", type=int, default=0, help="force the stage-1 threshold")
    p.add_argument("--dry", action="store_true")
    a = ap.parse_args()
    dict(data=make_data, train=train, calibrate=calibrate)[a.cmd](a)


if __name__ == "__main__":
    main()
