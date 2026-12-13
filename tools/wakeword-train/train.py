#!/usr/bin/env python3
"""Rounds 1 and 2: train one model size, fine-tune it quantisation-aware, export the container.

usage: train.py --size m [--tag r0] [--wintag r0] [--epochs 24] [--qat-epochs 6]
                [--hard feat/hard_<x>.npz,...] [--init ckpt.pt] [--threads 8]
output: $WAKEWORD_DATA/models/<size>_<tag>.{pt,wwm,json}

Batches: 22 % positive windows, 20 % confusable windows, 58 % windows cut from the negative
feature streams (40 % of those around mined false accepts, mine.py, when --hard is given).
Loss: per-step binary cross-entropy (labels from windows.py; -1 = not scored), plus the
cross-entropy of the worst step of every window's negative region (what a false accept is) and
of the best step inside the positive region of each positive window (what a detection is).
Window weights: ordinary negative audio 1.5, named confusables 1, single-phoneme neighbours 0.3.
"""
import argparse
import glob
import json
import os
import sys
import time

import numpy as np
import torch
import torch.nn.functional as F

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import device  # noqa: E402
import model as M  # noqa: E402
from common import FEAT, MODELS  # noqa: E402

WIN = 100

# share of the negative-stream windows per source
NEG_WEIGHTS = dict(
    ls100=0.22, musan_speech=0.12, musan_music=0.12, fleurs_ru=0.10, ls_dev_clean=0.05, ami_train=0.08, gtzan_train=0.06,
    esc50_train=0.03, demand_train=0.03, musan_noise=0.03, musan_noise_train=0.01, fleurs_ru_train=0.02, tts_sent=0.13,
)
# confusables that keep full weight whatever --named-weight says: the phrase's own halves and greetings
CORE_CONFUSABLES = {
    "t:grok", "t:grok!", "t:hey", "t:hey hey", "t:okay grok", "t:hi grok", "t:hello grok", "t:yo grok", "t:oh grok", "t:so grok",
    "t:грок", "t:хей", "t:эй", "t:окей, грок", "t:привет, грок", "t:алло, грок", "t:ґрок", "t:окей ґрок", "t:привіт ґрок",
    "t:hey google", "t:hey siri", "t:hey jarvis", "t:okay google", "t:alexa", "t:hey you", "t:hey there", "t:hey guys",
}
VAL_TAIL = 0.10  # the last 10 % of every negative stream is validation (never trained on, never mined)


class NegStreams:
    def __init__(self):
        self.arr, self.segs, self.names, self.w = [], [], [], []
        for f in sorted(glob.glob(os.path.join(FEAT, "neg_*.npy"))):
            name = os.path.basename(f)[4:-4]
            if name not in NEG_WEIGHTS:
                continue
            meta = json.load(open(f[:-4] + ".json"))
            segs = np.array(meta["segs"], dtype=np.int64)
            starts, ends = segs[:-1], segs[1:]
            ok = (ends - starts) >= WIN + 2
            self.arr.append(np.load(f, mmap_mode="r"))
            self.segs.append((starts[ok], ends[ok]))
            self.names.append(name)
            self.w.append(NEG_WEIGHTS[name])
        self.w = np.array(self.w) / np.sum(self.w)
        self.hours = {n: len(a) / 50 / 3600 for n, a in zip(self.names, self.arr)}

    def sample(self, rng, n, val=False):
        X = np.zeros((n, WIN, 32), dtype=np.int8)
        src = rng.choice(len(self.arr), size=n, p=self.w)
        for i, s in enumerate(src):
            starts, ends = self.segs[s]
            cut = int(len(starts) * (1 - VAL_TAIL))
            j = rng.integers(cut, len(starts)) if val else rng.integers(0, max(cut, 1))
            a = rng.integers(starts[j], ends[j] - WIN)
            X[i] = self.arr[s][a : a + WIN]
        return X

    def at(self, name, frame_end):
        """The window whose last frame is frame_end (clamped to the stream)."""
        a = self.arr[self.names.index(name)]
        e = int(min(max(frame_end, WIN), len(a)))
        return a[e - WIN : e]


POS_STEP_WEIGHT = 6.0  # weight of a positive step in the per-step term
POS_BEST_WEIGHT = 0.5  # weight of the "best moment" term


def loss_fn(logits, y, wwin=None):
    """logits [B, S], y [B, S] in {1, 0, -1}; wwin [B]: weight of each window's negative steps
    (below 1 for single-phoneme neighbours, above 1 for ordinary negative audio)."""
    valid = (y >= 0).float()
    tgt = (y == 1).float()
    if wwin is None:
        wwin = torch.ones(logits.shape[0])
    bce = F.binary_cross_entropy_with_logits(logits, tgt, reduction="none")
    # positives are rare among the steps: weight them up
    w = valid * torch.where(tgt > 0, torch.full_like(bce, POS_STEP_WEIGHT), wwin[:, None].expand_as(bce))
    per_step = (bce * w).sum() / w.sum()
    is_pos = (y == 1).any(dim=1)
    neg_region = (y == 0)
    worst = torch.where(neg_region, logits, torch.full_like(logits, -30.0)).amax(dim=1)
    # -log(1 - sigmoid) of the worst negative step of every window: this is what a false accept is
    l_neg = (F.softplus(worst) * wwin).sum() / wwin.sum()
    out = per_step + 1.0 * l_neg
    if is_pos.any():
        best = torch.where(y == 1, logits, torch.full_like(logits, -30.0)).amax(dim=1)[is_pos]
        out = out + POS_BEST_WEIGHT * F.softplus(-best).mean()
    return out


def freq_mask(x, rng):
    """SpecAugment on the feature windows (frequency only; time masks would hide the final /k/)."""
    b = x.shape[0]
    for _ in range(2):
        w = rng.integers(0, 5, size=b)
        f0 = rng.integers(0, 32 - 4, size=b)
        for i in np.nonzero(w)[0]:
            if rng.random() < 0.5:
                x[i, :, f0[i] : f0[i] + w[i]] = 0
    return x


def evaluate(model, val, negs, rng):
    """Window-level proxy metrics on the validation voices (the real evaluation is evaluate.py)."""
    model.eval()
    with torch.no_grad():
        def probs(X):
            out = []
            for i in range(0, len(X), 1024):
                out.append(torch.sigmoid(model(torch.from_numpy(X[i : i + 1024]))).numpy())
            return np.concatenate(out)

        P = probs(val["X"])
        Y = val["Y"]
        cat = val["cat"]
        pos = cat == 0
        pos_best = np.where(Y[pos] == 1, P[pos], 0).max(axis=1)
        # early fires on positives count as confusable-like errors
        conf_worst = P[cat == 1].max(axis=1)
        Xn = negs.sample(rng, 20000, val=True)
        neg_worst = probs(Xn).max(axis=1)
    res = {}
    for name, target in (("neg0.1%", 0.001), ("neg0.02%", 0.0002)):
        thr = float(np.quantile(neg_worst, 1 - target))
        thr = max(thr, 0.05)
        res[name] = dict(thr=round(thr, 3), det=float((pos_best >= thr).mean()), conf=float((conf_worst >= thr).mean()))
    res["det@0.5"] = float((pos_best >= 0.5).mean())
    res["conf@0.5"] = float((conf_worst >= 0.5).mean())
    res["neg@0.5"] = float((neg_worst >= 0.5).mean())
    return res


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--size", default="m")
    ap.add_argument("--tag", default="r0")
    ap.add_argument("--wintag", default="r0", help="window sets to train on, comma separated; validation uses the first")
    ap.add_argument("--epochs", type=int, default=24)
    ap.add_argument("--qat-epochs", type=int, default=6)
    ap.add_argument("--steps", type=int, default=500)
    ap.add_argument("--batch", type=int, default=384)
    ap.add_argument("--lr", type=float, default=3e-3)
    ap.add_argument("--hard", default="", help="mined false accepts (mine.py), comma separated")
    ap.add_argument("--hard-share", type=float, default=0.4, help="share of the negative windows taken around mined false accepts")
    ap.add_argument("--conf-share", type=float, default=0.20, help="share of confusable windows in a batch")
    ap.add_argument("--neighbour-weight", type=float, default=0.3, help="loss weight of single-phoneme neighbours")
    ap.add_argument("--neg-weight", type=float, default=1.5, help="loss weight of ordinary negative audio")
    ap.add_argument("--named-weight", type=float, default=1.0, help="loss weight of the named confusables other than the core ones")
    ap.add_argument("--init", default="")
    ap.add_argument("--threads", type=int, default=8)
    ap.add_argument("--seed", type=int, default=0)
    a = ap.parse_args()
    torch.set_num_threads(a.threads)
    torch.set_flush_denormal(True)
    torch.manual_seed(a.seed)
    rng = np.random.default_rng(a.seed)
    os.makedirs(MODELS, exist_ok=True)

    tags = a.wintag.split(",")
    parts = [np.load(os.path.join(FEAT, f"win_train_{t}.npz")) for t in tags]
    X = np.concatenate([p["X"] for p in parts])
    Y = np.concatenate([p["Y"] for p in parts])
    cat = np.concatenate([p["cat"] for p in parts])
    # single-phoneme neighbours of the phrase count for less than other negatives
    def key_weight(k):
        k = str(k)
        if k.startswith(("sub:", "ins:")):
            return a.neighbour_weight
        return 1.0 if k in CORE_CONFUSABLES else a.named_weight

    wkey = np.concatenate([np.array([key_weight(k) for k in p["keys"]], dtype=np.float32)[p["key"]] for p in parts])
    wkey[cat == 0] = 1.0
    del parts
    val = dict(np.load(os.path.join(FEAT, f"win_val_{tags[0]}.npz")))
    pos_idx, conf_idx = np.nonzero(cat == 0)[0], np.nonzero(cat == 1)[0]
    negs = NegStreams()
    print("windows:", len(pos_idx), "pos,", len(conf_idx), "conf; negative streams (h):", {k: round(v, 1) for k, v in negs.hours.items()}, flush=True)
    hard = None
    if a.hard:
        hard = []
        for path in a.hard.split(","):
            h = np.load(path, allow_pickle=True)
            hard += [(str(n), int(f)) for n, f in zip(h["name"], h["frame"]) if str(n) in negs.names]
        print("hard negatives:", len(hard), flush=True)

    model = M.Net(a.size)
    if a.init:
        model.load_state_dict(torch.load(a.init)["float"])
        print("initialised from", a.init, flush=True)
    n_pos, n_conf = int(a.batch * 0.22), int(a.batch * a.conf_share)
    n_neg = a.batch - n_pos - n_conf

    def batch():
        xi = np.sort(np.concatenate([rng.choice(pos_idx, n_pos), rng.choice(conf_idx, n_conf)]))
        xb = X[xi]
        yb = Y[xi]
        wb = np.concatenate([wkey[xi], np.full(n_neg, a.neg_weight, dtype=np.float32)])
        xn = negs.sample(rng, n_neg)
        if hard:
            k = int(n_neg * a.hard_share)
            for i in range(k):
                name, f = hard[rng.integers(len(hard))]
                xn[i] = negs.at(name, f + rng.integers(2, 40))
        xb = np.concatenate([xb, xn])
        yb = np.concatenate([yb, np.zeros((n_neg, yb.shape[1]), dtype=np.int8)])
        # random stride phase: drop the first frame of half of the batch
        sh = rng.random(len(xb)) < 0.5
        xb[sh, :-1] = xb[sh, 1:]
        xb = freq_mask(xb, rng)
        return torch.from_numpy(xb), torch.from_numpy(yb), torch.from_numpy(wb)

    def run_phase(name, epochs, lr):
        opt = torch.optim.AdamW(model.parameters(), lr=lr, weight_decay=1e-4)
        sched = torch.optim.lr_scheduler.OneCycleLR(opt, max_lr=lr, total_steps=epochs * a.steps, pct_start=0.15)
        for ep in range(epochs):
            model.train()
            t0 = time.time()
            tot = 0.0
            t_data = 0.0
            for _ in range(a.steps):
                td = time.time()
                xb, yb, wb = batch()
                t_data += time.time() - td
                loss = loss_fn(model(xb), yb, wb)
                opt.zero_grad()
                loss.backward()
                torch.nn.utils.clip_grad_norm_(model.parameters(), 5.0)
                opt.step()
                sched.step()
                tot += float(loss.detach())
            t_train = time.time() - t0
            ev = evaluate(model, val, negs, np.random.default_rng(1))
            print(f"{name} {ep + 1}/{epochs} loss {tot / a.steps:.4f} {t_train:.0f}s (data {t_data:.0f}s) + eval {time.time() - t0 - t_train:.0f}s "
                  f"det@neg0.1% {ev['neg0.1%']['det']:.3f} (conf {ev['neg0.1%']['conf']:.3f}) "
                  f"det@neg0.02% {ev['neg0.02%']['det']:.3f} (conf {ev['neg0.02%']['conf']:.3f}) "
                  f"@0.5: det {ev['det@0.5']:.3f} conf {ev['conf@0.5']:.3f} neg {ev['neg@0.5']:.4f}", flush=True)
        return ev

    out = os.path.join(MODELS, f"{a.size}_{a.tag}")
    ev_f = run_phase("float", a.epochs, a.lr)
    state_float = {k: v.clone() for k, v in model.state_dict().items()}
    model.eval()
    model.fold()
    ev_fold = evaluate(model, val, negs, np.random.default_rng(1))
    print("after folding + quantisation, before QAT:", json.dumps(ev_fold["neg0.1%"]), flush=True)
    ev_q = run_phase("qat", a.qat_epochs, a.lr * 0.1) if a.qat_epochs else ev_fold
    torch.save(dict(float=state_float, qat=model.state_dict(), size=a.size, val_float=ev_f, val_qat=ev_q), out + ".pt")
    blob = M.pack(model.export())
    open(out + ".wwm", "wb").write(blob)
    # integer model against the fake-quantised one on the validation windows
    dev = device.Model(blob)
    model.eval()
    xs = val["X"][:512]
    with torch.no_grad():
        ref = model(torch.from_numpy(xs)).numpy()
    got = np.stack([dev.run(x).astype(np.float32) / 16.0 for x in xs])
    d = np.abs(np.clip(ref, -8, 7.94) - got)
    print(f"exported {out}.wwm: {len(blob)} bytes; int8 vs fake-quant logits: mean |d| {d.mean():.3f}, p99 {np.quantile(d, 0.99):.3f}, max {d.max():.3f}", flush=True)
    json.dump(dict(size=a.size, bytes=len(blob), params=M.n_params(a.size), val_float=ev_f, val_qat=ev_q, int_vs_fq_mean=float(d.mean())), open(out + ".json", "w"), indent=1)


if __name__ == "__main__":
    main()
