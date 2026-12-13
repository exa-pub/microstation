#!/usr/bin/env python3
"""Round 3: fine-tune a round-2 checkpoint (train.py) with another choice of confusables and more
windows, then quantisation-aware, with output calibration; export the container.

Objective as in train.py: every 40 ms step of every window is scored; inside a positive window
only the block 20..260 ms after the /k/ is positive, the phrase itself and the time from 0.5 s
after it are not scored; plus the "worst negative step" and "best positive step" terms.

Confusables (cat 1 windows):
  --conf-set tier   all of them, single-phoneme neighbours at weight 0.3; with --near-weight w
                    the near tier (phrases.tier) at w and the rest at 1 (0: the exact model)
  --conf-set core   only the two halves alone and other assistants' wake words (the wide models)

usage: finetune.py --tag m_r3 --arch m --init models/m_r2.pt [--wintag r0,r1b] [--conf-set core]
                   [--qat-epochs 3] [--calib 2] [--hard feat/hard_<x>.npz,...]
output: $WAKEWORD_DATA/models/<tag>.{pt,wwm}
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
import phrases  # noqa: E402
from common import FEAT, MODELS  # noqa: E402
from windows import load_rows  # noqa: E402

STEP_S = 0.04  # one network step: two 20 ms frames
NEG_WEIGHTS = dict(
    ls100=0.22, musan_speech=0.12, musan_music=0.12, fleurs_ru=0.10, ls_dev_clean=0.05, ami_train=0.08, gtzan_train=0.06,
    esc50_train=0.03, demand_train=0.03, musan_noise=0.03, musan_noise_train=0.01, fleurs_ru_train=0.02, tts_sent=0.13,
)
# --conf-set core: the only confusables trained as negatives
CORE_SET = {"t:grok", "t:grok!", "t:hey", "t:hey hey", "t:грок", "t:хей", "t:эй", "t:ґрок", "t:hey google", "t:hey siri", "t:hey jarvis",
            "t:okay google", "t:alexa", "t:алиса", "t:окей, гугл", "t:привет, сири", "t:хей, гугл"}


class Windows:
    """The windows of windows.py: X [N, 100, 32], t_end (nan for confusables), cat, key."""

    def __init__(self, tags):
        X, te, cat, keys = [], [], [], []
        for tag in tags:
            z = np.load(os.path.join(FEAT, f"win_train_{tag}.npz"))
            X.append(z["X"])
            te.append(z["t_end"])
            cat.append(z["cat"])
            keys.append(z["keys"][z["key"]])
        self.X = np.concatenate(X)
        self.t_end = np.concatenate(te)
        self.cat = np.concatenate(cat)
        self.key = np.concatenate(keys)
        self.pos = np.nonzero(self.cat == 0)[0]
        self.conf = np.nonzero(self.cat == 1)[0]


class NegStreams:
    """The negative feature streams of negatives.py; the last 10 % of each is validation."""

    def __init__(self):
        self.arr, self.segs, self.names, self.w = [], [], [], []
        for f in sorted(glob.glob(os.path.join(FEAT, "neg_*.npy"))):
            name = os.path.basename(f)[4:-4]
            if name not in NEG_WEIGHTS:
                continue
            segs = np.array(json.load(open(f[:-4] + ".json"))["segs"], dtype=np.int64)
            self.arr.append(np.load(f, mmap_mode="r"))
            self.segs.append((segs[:-1], segs[1:]))
            self.names.append(name)
            self.w.append(NEG_WEIGHTS[name])
        self.w = np.array(self.w) / np.sum(self.w)
        self.hours = {n: len(a) / 50 / 3600 for n, a in zip(self.names, self.arr)}

    def sample(self, rng, n, T, tail=0.10):
        X = np.zeros((n, T, 32), dtype=np.int8)
        src = rng.choice(len(self.arr), size=n, p=self.w)
        for i, s in enumerate(src):
            starts, ends = self.segs[s]
            ok = np.nonzero(ends - starts >= T + 2)[0]
            cut = int(len(ok) * (1 - tail))
            j = ok[rng.integers(0, max(cut, 1))]
            a = rng.integers(starts[j], ends[j] - T)
            X[i] = self.arr[s][a : a + T]
        return X

    def at(self, name, frame_end, T):
        a = self.arr[self.names.index(name)]
        e = int(min(max(frame_end, T), len(a)))
        return a[e - T : e]


def labels(t_end, S):
    """Per-step labels [n, S] in {1, 0, -1 (not scored)} for windows with phrase end t_end (nan: none)."""
    tau = (np.arange(S) + 1) * STEP_S
    y = np.zeros((len(t_end), S), dtype=np.int8)
    te = np.where(np.isnan(t_end), 1e9, t_end)[:, None]
    y[(tau[None, :] >= te - 0.12) & (tau[None, :] <= te + 0.50)] = -1
    y[(tau[None, :] >= te + 0.02) & (tau[None, :] <= te + 0.26)] = 1
    return y


def loss_fn(logits, y, wwin):
    valid = (y >= 0).float()
    tgt = (y == 1).float()
    bce = F.binary_cross_entropy_with_logits(logits, tgt, reduction="none")
    w = valid * torch.where(tgt > 0, torch.full_like(bce, 6.0), wwin[:, None].expand_as(bce))
    out = (bce * w).sum() / w.sum()
    worst = torch.where(y == 0, logits, torch.full_like(logits, -30.0)).amax(dim=1)
    out = out + (F.softplus(worst) * wwin).sum() / wwin.sum()
    is_pos = (y == 1).any(dim=1)
    if is_pos.any():
        best = torch.where(y == 1, logits, torch.full_like(logits, -30.0)).amax(dim=1)[is_pos]
        out = out + 0.5 * F.softplus(-best).mean()
    return out


def freq_mask(x, rng):
    b, _, f = x.shape
    for _ in range(2):
        w = rng.integers(0, 5, size=b)
        f0 = rng.integers(0, f - 4, size=b)
        for i in np.nonzero(w)[0]:
            if rng.random() < 0.5:
                x[i, :, f0[i] : f0[i] + w[i]] = 0
    return x


def count_fires(s, thr, refractory):
    """The detector's firing rule on a float trace (see common.fires)."""
    cand = np.nonzero(s >= thr)[0]
    if len(cand) == 0:
        return 0
    low = np.concatenate([[0], np.cumsum(s < thr / 2)])
    n, last = 0, -10**9
    for i in cand.tolist():
        armed = last < 0 or (low[i] - low[last + 1]) > 0
        if armed and i - last >= refractory:
            n += 1
            last = i
    return n


def output_calibration(model, negs, a, target_fa=0.1, at_logit=2.0):
    """(shift, tau) such that the threshold with about `target_fa` false accepts per hour on the
    validation tails of the recorded negative streams lands at an exported logit of `at_logit`
    (score about 225 of 255), with the scale compressed by tau = --calib. Without it a
    well-separated model needs thresholds of 250..254, where one step of the score is a factor
    of two in false accepts."""
    refr = int(round(1.5 / STEP_S))
    traces = []
    hours = 0.0
    with torch.no_grad():
        for name, arr, (starts, ends) in zip(negs.names, negs.arr, negs.segs):
            if name == "tts_sent":
                continue
            cut = int(len(starts) * 0.9)
            for s0, s1 in zip(starts[cut:], ends[cut:]):
                x = torch.from_numpy(np.ascontiguousarray(arr[s0:s1]))[None]
                p = torch.sigmoid(model(x).double())[0]
                if a.smooth > 1:
                    p = F.avg_pool1d(F.pad(p[None, None, :], (a.smooth - 1, 0)), a.smooth, 1)[0, 0]
                traces.append(torch.logit(p.clamp(1e-12, 1 - 1e-12)).numpy())
                hours += (s1 - s0) / 50 / 3600
    mx = np.array([t.max() for t in traces])
    cand = np.sort(mx)[::-1][:400]
    best = float(cand[0]) + 0.5
    for L in cand:  # the lowest threshold that still meets the target
        n = sum(count_fires(t, L, refr) if L > 0 else 0 for t, m in zip(traces, mx) if m >= L)
        if n / hours > target_fa:
            break
        best = float(L)
    return (best - at_logit * a.calib, float(a.calib))


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--tag", required=True)
    ap.add_argument("--arch", default="m", choices=["s", "m", "l"])
    ap.add_argument("--init", required=True, help="checkpoint to start from (train.py or finetune.py)")
    ap.add_argument("--wintag", default="r0,r1b", help="window sets (windows.py), comma separated")
    ap.add_argument("--epochs", type=int, default=20)
    ap.add_argument("--qat-epochs", type=int, default=0, help="fold batch norm and fine-tune quantisation-aware")
    ap.add_argument("--calib", type=float, default=0.0, help="with --qat-epochs: output calibration (0: off)")
    ap.add_argument("--steps", type=int, default=500)
    ap.add_argument("--batch", type=int, default=384)
    ap.add_argument("--lr", type=float, default=3e-3)
    ap.add_argument("--pos-share", type=float, default=0.22)
    ap.add_argument("--conf-share", type=float, default=0.20)
    ap.add_argument("--conf-set", default="tier", choices=["tier", "core"])
    ap.add_argument("--near-weight", type=float, default=-1.0)
    ap.add_argument("--neg-weight", type=float, default=1.5, help="weight of ordinary negative audio")
    ap.add_argument("--hard", default="", help="mined false accepts (mine.py), comma separated")
    ap.add_argument("--hard-share", type=float, default=0.4)
    ap.add_argument("--smooth", type=int, default=2)
    ap.add_argument("--threads", type=int, default=4)
    ap.add_argument("--seed", type=int, default=0)
    a = ap.parse_args()
    torch.set_num_threads(a.threads)
    torch.set_flush_denormal(True)
    torch.manual_seed(a.seed)
    rng = np.random.default_rng(a.seed)
    win = Windows(a.wintag.split(","))
    T = win.X.shape[1]
    S = T // 2
    negs = NegStreams()
    wkey = np.array([0.3 if str(k).startswith(("sub:", "ins:")) else 1.0 for k in win.key], dtype=np.float32)
    wkey[win.cat == 0] = 1.0
    conf_idx = win.conf
    if a.near_weight >= 0:
        kt = phrases.key_tiers(load_rows("train"))
        near = np.array([kt.get(str(k), "far") == "near" for k in win.key]) & (win.cat == 1)
        wkey[win.cat == 1] = 1.0
        wkey[near] = a.near_weight
        if a.near_weight == 0:
            conf_idx = win.conf[~near[win.conf]]
        print(f"confusable windows: {int(near.sum())} near (weight {a.near_weight}), {int((win.cat == 1).sum() - near.sum())} far", flush=True)
    if a.conf_set == "core":
        conf_idx = win.conf[np.array([str(k) in CORE_SET for k in win.key[win.conf]])]
        wkey[win.cat == 1] = 1.0
        print(f"confusable windows used: {len(conf_idx)} (core set)", flush=True)
    hard = []
    for path in [p for p in a.hard.split(",") if p]:
        h = np.load(path, allow_pickle=True)
        hard += [(str(n), int(f)) for n, f in zip(h["name"], h["frame"]) if str(n) in negs.names]
    print(f"{a.tag}: arch {a.arch}; windows {len(win.pos)} pos, {len(win.conf)} conf; negatives {sum(negs.hours.values()):.0f} h; hard {len(hard)}", flush=True)
    model = M.Net(a.arch)
    model.load_state_dict(torch.load(a.init, weights_only=False)["float"])
    n_pos, n_conf = int(a.batch * a.pos_share), int(a.batch * a.conf_share)
    n_neg = a.batch - n_pos - n_conf

    def batch():
        xi = np.sort(rng.choice(win.pos, n_pos))
        if n_conf:
            xi = np.sort(np.concatenate([xi, rng.choice(conf_idx, n_conf)]))
        xb = win.X[xi]
        te = win.t_end[xi].copy()
        te[win.cat[xi] != 0] = np.nan
        yb = labels(te, S)
        wb = np.concatenate([wkey[xi], np.full(n_neg, a.neg_weight, dtype=np.float32)])
        xn = negs.sample(rng, n_neg, T)
        if hard:
            for i in range(int(n_neg * a.hard_share)):
                name, f = hard[rng.integers(len(hard))]
                xn[i] = negs.at(name, f + rng.integers(2, 40), T)
        xb = np.concatenate([xb, xn])
        yb = np.concatenate([yb, np.zeros((n_neg, S), dtype=np.int8)])
        sh = rng.random(len(xb)) < 0.5  # random stride phase: drop the first frame of half of the batch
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
            for _ in range(a.steps):
                xb, yb, wb = batch()
                loss = loss_fn(model(xb), yb, wb)
                opt.zero_grad()
                loss.backward()
                torch.nn.utils.clip_grad_norm_(model.parameters(), 5.0)
                opt.step()
                sched.step()
                tot += float(loss.detach())
            print(f"{name} {ep + 1}/{epochs} loss {tot / a.steps:.4f} {time.time() - t0:.0f}s", flush=True)

    run_phase("float", a.epochs, a.lr)
    model.eval()
    ck = dict(float={k: v.clone() for k, v in model.state_dict().items()}, size=a.arch, args=vars(a))
    if a.qat_epochs:
        model.fold()
        run_phase("qat", a.qat_epochs, a.lr * 0.1)
        model.eval()
        ck["qat"] = model.state_dict()
        calib = (0.0, 1.0)
        if a.calib > 0:
            calib = output_calibration(model, negs, a)
            print(f"output calibration: exported logit = (logit - {calib[0]:.2f}) / {calib[1]:.1f}", flush=True)
        ck["calib"] = calib
    os.makedirs(MODELS, exist_ok=True)
    out = os.path.join(MODELS, a.tag)
    torch.save(ck, out + ".pt")
    blob = M.export_checkpoint(ck)
    open(out + ".wwm", "wb").write(blob)
    if a.qat_epochs:  # the integer network against the fake-quantised one
        calib = ck["calib"]
        xs = win.X[win.pos[:256]]
        with torch.no_grad():
            ref = (model(torch.from_numpy(np.ascontiguousarray(xs))).numpy() - calib[0]) / calib[1]
        dev = device.Model(blob)
        got = np.stack([dev.run(x).astype(np.float32) / 16.0 for x in xs])
        d = np.abs(np.clip(ref, -8, 7.94) - got)
        print(f"exported {out}.wwm: {len(blob)} bytes; int8 vs fake-quant logits: mean |d| {d.mean():.3f}, max {d.max():.3f}", flush=True)


if __name__ == "__main__":
    main()
