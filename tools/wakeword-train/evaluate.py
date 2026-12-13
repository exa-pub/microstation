#!/usr/bin/env python3
"""Evaluation of an exported model with the device detector, on held-out data only.

`run` drives the Rust streaming detector (front-end, gate, network, smoothing; through ffi/) over
rendered audio, saved as one .npz per model:

  neg    continuous negative audio by type -> per-frame score traces (false accepts per hour)
  pos    held-out voices and engines saying the phrase at controlled SNR / distance -> score in
         the hit window (false rejects), latency
  conf   held-out voices saying each confusable phrase -> score (the confusable matrix)

`report` turns a run into tables at the thresholds in the model's header. `slice` writes a slice
of the same evaluation as WAV files with a manifest, so that the Rust detector can be checked
without Python: `wakeword-cli eval <dir>/manifest.tsv` and the crate test `tests/evalset.rs`.
Its `expected.json` holds, per label, what the detector found when driven from Python, and the
script fails if the NumPy decision logic (common.fires, used for threshold sweeps) disagrees.

usage: evaluate.py run models/m_r3.wwm [--workers 7] [--quick]
       evaluate.py report models/m_r3.wwm [--md out.md] [--json out.json] [--brief]
       evaluate.py slice crates/wakeword/models/hey_grok_m.wwm      (-> $WAKEWORD_DATA/evalset)
output: $WAKEWORD_DATA/eval/<model>.npz
"""
import argparse
import glob
import hashlib
import json
import multiprocessing as mp
import os
import sys
import time

import numpy as np
import soundfile as sf
from scipy import signal

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import augment as A  # noqa: E402
import common as C  # noqa: E402
import device  # noqa: E402
import windows as W  # noqa: E402
from common import DATA, RAW, SR  # noqa: E402

EVAL = os.path.join(DATA, "eval")
SEG_S = 60
SLICE = 56  # frames of score kept per positive trial, starting 0.4 s before the phrase end

_scene = None
_model = None
_rows = None
_packs = {}


def seed_of(*parts):
    return int.from_bytes(hashlib.sha256("|".join(map(str, parts)).encode()).digest()[:8], "little")


def _init(blob, rows):
    global _scene, _model, _rows
    _scene = W.Scene("test")
    _model = device.Model(blob)
    _rows = rows


def pack(name):
    if name not in _packs:
        _packs[name] = C.Pack(name)
    return _packs[name]


def scores_of(pcm):
    _, tr = _model.detect(pcm, threshold=255, gate=True)
    return tr["score"].copy(), int(tr["gate_open"].sum())


# ----------------------------------------------------------------------------------------------
# negative streams
# ----------------------------------------------------------------------------------------------
def read_files(files, rng, gap=(0.2, 1.5)):
    parts = []
    for f in files:
        x, _ = sf.read(f, dtype="float32")
        parts += [x, np.zeros(int(rng.uniform(*gap) * SR), dtype=np.float32)]
    return np.concatenate(parts)


def read_rows(rows, rng, gap=(0.3, 2.0)):
    parts = []
    for r in rows:
        parts += [W.read_clip(r), np.zeros(int(rng.uniform(*gap) * SR), dtype=np.float32)]
    return np.concatenate(parts)


def pack_audio(name, offset, n):
    return pack(name).read_range(offset, n).astype(np.float32) / 32768.0


def random_rir(rng):
    return _scene.rirs[rng.integers(len(_scene.rirs))]["h"]


def render_neg(task):
    kind, idx, spec = task
    rng = np.random.default_rng(seed_of("neg", kind, idx))
    if kind == "clean_speech":
        x = read_files(spec, rng)
        pcm = A.finish(x, rng, level_db=rng.uniform(-40, -16))
    elif kind == "noisy_speech":
        x = read_files(spec, rng)
        if rng.random() < 0.7:
            x = A.apply_rir(x, random_rir(rng))
        ref = A.active_rms(x)
        n, _ = _scene.bank.sample(rng, len(x))
        x = A.mix_at_snr(x, n, rng.uniform(0.0, 20.0), ref)
        pcm = A.finish(x, rng, ref_rms=ref)
    elif kind in ("russian_speech", "conversational", "music", "noise"):
        x = pack_audio(*spec) if isinstance(spec, tuple) else read_rows(spec, rng)
        if kind == "noise":
            pcm = A.finish(x, rng, level_db=rng.uniform(-50, -12))
        else:
            if rng.random() < 0.5:
                x = A.apply_rir(x, random_rir(rng))
            ref = A.active_rms(x)
            if kind == "russian_speech" and rng.random() < 0.5:
                n, _ = _scene.bank.sample(rng, len(x))
                x = A.mix_at_snr(x, n, rng.uniform(0.0, 20.0), ref)
            pcm = A.finish(x, rng, ref_rms=ref)
    elif kind == "device_voice":
        x = read_rows(spec, rng)
        if rng.random() < 0.5:
            x = A.apply_rir(x, random_rir(rng))
        pcm = A.finish(x, rng, level_db=rng.uniform(-36, -12))
    elif kind == "tv_like":
        # speech over a music bed with occasional effects, band-limited as by a small loudspeaker,
        # then the room and the room's own noise
        sp, mus = spec
        x = pack_audio(*sp) if isinstance(sp, tuple) else read_files(sp, rng, gap=(0.1, 0.8))
        m = pack_audio(*mus)
        m = np.resize(m, len(x))
        ref = A.active_rms(x)
        x = A.mix_at_snr(x, m, rng.uniform(0.0, 15.0), ref)
        if rng.random() < 0.5:
            ev, _ = _scene.bank.sample(rng, len(x), "event")
            x = A.mix_at_snr(x, ev, rng.uniform(0.0, 12.0), ref)
        sos = signal.butter(2, [rng.uniform(100, 250), rng.uniform(4500, 7000)], "bandpass", fs=SR, output="sos")
        x = signal.sosfilt(sos, x).astype(np.float32)
        x = A.apply_rir(x, random_rir(rng))
        ref = A.active_rms(x)
        n, _ = _scene.bank.sample(rng, len(x), "env")
        x = A.mix_at_snr(x, n, rng.uniform(15.0, 30.0), ref)
        pcm = A.finish(x, rng, ref_rms=ref)
    else:
        raise ValueError(kind)
    s, opened = scores_of(pcm)
    return kind, idx, s, opened


def neg_tasks(rows, quick):
    tasks = []
    rng = np.random.default_rng(99)

    def group_files(sub, kind, k=0):
        files = sorted(glob.glob(os.path.join(RAW, "librispeech", sub, "*", "*", "*.flac")))
        acc, dur = [], 0.0
        for f in files:
            acc.append(f)
            dur += sf.info(f).duration
            if dur >= SEG_S:
                tasks.append((kind, k, acc))
                acc, dur, k = [], 0.0, k + 1
        return k

    # read speech without added noise: test-clean and dev-other (neither is used for training)
    k = group_files("test-clean", "clean_speech")
    group_files("dev-other", "clean_speech", k)
    # read speech in noise and rooms: test-other
    group_files("test-other", "noisy_speech")

    def group_pack(name, kind, frac=(0.0, 1.0), seg=SEG_S, start_idx=0):
        p = C.Pack(name)
        k = start_idx
        acc_off, acc_n = None, 0
        for r in p.rows:
            a, b = int(r["n"] * frac[0]), int(r["n"] * frac[1])
            if r["n"] >= seg * SR:  # long recordings: cut into segments
                for off in range(a, b - 5 * SR, seg * SR):
                    tasks.append((kind, k, (name, r["offset"] + off, min(seg * SR, b - off))))
                    k += 1
            else:  # short clips are adjacent in the pack: take runs of them
                if acc_off is None:
                    acc_off, acc_n = r["offset"], 0
                acc_n += r["n"]
                if acc_n >= seg * SR:
                    tasks.append((kind, k, (name, acc_off, acc_n)))
                    k += 1
                    acc_off = None
        if acc_off is not None and acc_n > 5 * SR:
            tasks.append((kind, k, (name, acc_off, acc_n)))
            k += 1
        return k

    k = group_pack("fleurs_ru_test", "russian_speech")
    ru_sent = [r for r in rows if r["cat"] == "sent" and r["accent"] == "ru"]
    for i in range(0, len(ru_sent), 12):
        tasks.append(("russian_speech", k, ru_sent[i : i + 12]))
        k += 1
    group_pack("ami_test", "conversational", frac=(0.0, 0.6))
    group_pack("gtzan_test", "music")
    k = group_pack("esc50_test", "noise")
    k = group_pack("demand_test", "noise", start_idx=k)
    if C.pack_exists("musan_noise_test"):
        group_pack("musan_noise_test", "noise", start_idx=k)
    sent = [r for r in rows if r["cat"] == "sent" and r["accent"] != "ru"]
    order = rng.permutation(len(sent))
    for k, i in enumerate(range(0, len(order), 10)):
        tasks.append(("device_voice", k, [sent[j] for j in order[i : i + 10]]))
    # TV-like: the rest of the meetings, read speech and synthetic voices over music
    gt = C.Pack("gtzan_test")
    ami = C.Pack("ami_test")
    k = 0
    for r in ami.rows:
        a = int(r["n"] * 0.6)
        for off in range(a, r["n"] - 5 * SR, SEG_S * SR):
            m = gt.rows[rng.integers(len(gt.rows))]
            tasks.append(("tv_like", k, ((ami.name, r["offset"] + off, min(SEG_S * SR, r["n"] - off)), (gt.name, m["offset"], m["n"]))))
            k += 1
    files = sorted(glob.glob(os.path.join(RAW, "librispeech", "test-clean", "*", "*", "*.flac")))
    order = rng.permutation(len(files))
    for i in range(0, 90 * 8, 8):
        m = gt.rows[rng.integers(len(gt.rows))]
        tasks.append(("tv_like", k, ([files[j] for j in order[i : i + 8]], (gt.name, m["offset"], m["n"]))))
        k += 1
    if quick:
        tasks = tasks[::8]
    return tasks


# ----------------------------------------------------------------------------------------------
# positives and confusables
# ----------------------------------------------------------------------------------------------
def prep_row(row):
    """Kokoro clips carry no alignment: the phrase is the clip (or somewhere in it, with a carrier)."""
    if row.get("t1") is None:
        dur = row["n"] / SR
        row = dict(row, t0=0.02, t1=dur - 0.02, noalign=True)
    return row


def trial(task):
    kind, ridx, cond = task
    row = prep_row(_rows[ridx])
    rng = np.random.default_rng(seed_of(kind, row["id"], cond))
    kw = dict(ctx=1.5, u_hi=1.3, extras=False, speed=False)
    if cond == "clean":
        pcm, t_end, info = _scene.render(row, rng, clean=True, **kw)
    elif cond.startswith("snr"):
        pcm, t_end, info = _scene.render(row, rng, snr_db=float(cond[3:]), **kw)
    elif cond.startswith("dist"):
        d = float(cond[4:])
        sims = [h for h in _scene.rirs if h["kind"] == "sim" and abs(h["dist"] - d) < 1e-6]
        pcm, t_end, info = _scene.render(row, rng, snr_db=20.0, rir=sims[rng.integers(len(sims))], noise_kind="env", **kw)
    else:
        raise ValueError(cond)
    s, opened = scores_of(pcm)
    ctx = info["ctx"]
    ft = (np.arange(len(s)) + 1) * 0.02
    if kind == "pos":
        t_end_abs = ctx + t_end
        t_start_abs = t_end_abs - (row["t1"] - row["t0"])
        if row.get("noalign") and (row.get("cont") or row.get("lead")):
            t_start_abs, t_end_abs = info["a0"], info["a1"]
        win = (ft >= t_start_abs + 0.15) & (ft <= t_end_abs + 0.6)
        pre = ft < t_start_abs + 0.15
        f0 = int(round((t_end_abs - 0.4) / 0.02)) - 1
        sl = np.zeros(SLICE, dtype=np.uint8)
        seg = s[max(f0, 0) : f0 + SLICE]
        sl[: len(seg)] = seg
        return kind, ridx, cond, int(s[win].max()) if win.any() else 0, int(s[pre].max()) if pre.any() else 0, sl, info.get("noise") or "", opened, len(s)
    win = (ft >= info["a0"] + 0.15) & (ft <= info["a1"] + 0.6)
    return kind, ridx, cond, int(s[win].max()) if win.any() else 0, 0, None, info.get("noise") or "", opened, len(s)


def run(a):
    blob = open(a.model, "rb").read()
    rows = W.load_rows("test")
    name = os.path.basename(a.model).replace(".wwm", "") + (".quick" if a.quick else "")
    os.makedirs(EVAL, exist_ok=True)
    out = {}
    t0 = time.time()
    with mp.Pool(a.workers, initializer=_init, initargs=(blob, rows)) as pool:
        tasks = neg_tasks(rows, a.quick)
        kinds, traces, opened = [], [], []
        for kind, idx, s, op in pool.imap_unordered(render_neg, tasks, chunksize=2):
            kinds.append(kind)
            traces.append(s)
            opened.append(op)
        order = np.argsort(np.array(kinds), kind="stable")
        out["neg_kind"] = np.array(kinds)[order]
        out["neg_len"] = np.array([len(traces[i]) for i in order])
        out["neg_open"] = np.array([opened[i] for i in order])
        out["neg_scores"] = np.concatenate([traces[i] for i in order])
        hrs = {k: float(out["neg_len"][out["neg_kind"] == k].sum() / 50 / 3600) for k in sorted(set(kinds))}
        print(f"neg: {sum(hrs.values()):.1f} h in {time.time() - t0:.0f}s", {k: round(v, 2) for k, v in hrs.items()}, flush=True)
        tasks = []
        pos = [i for i, r in enumerate(rows) if r["cat"] == "pos"]
        conf = [i for i, r in enumerate(rows) if r["cat"] in ("conf", "tol")]
        if a.quick:
            pos, conf = pos[::6], conf[::6]
        for i in pos:
            for c in ("clean", "snr20", "snr10", "snr5", "snr0"):
                tasks.append(("pos", i, c))
        for i in pos[::3]:
            for c in ("dist0.3", "dist1.0", "dist2.0", "dist4.0"):
                tasks.append(("pos", i, c))
        for i in conf:
            for c in ("clean", "snr10"):
                tasks.append(("conf", i, c))
        res = list(pool.imap_unordered(trial, tasks, chunksize=16))
        for kind in ("pos", "conf"):
            rs = [r for r in res if r[0] == kind]
            out[f"{kind}_row"] = np.array([r[1] for r in rs])
            out[f"{kind}_cond"] = np.array([r[2] for r in rs])
            out[f"{kind}_score"] = np.array([r[3] for r in rs], dtype=np.uint8)
            out[f"{kind}_noise"] = np.array([r[6] for r in rs])
            out[f"{kind}_open"] = np.array([r[7] for r in rs])
            out[f"{kind}_frames"] = np.array([r[8] for r in rs])
            if kind == "pos":
                out["pos_pre"] = np.array([r[4] for r in rs], dtype=np.uint8)
                out["pos_slice"] = np.stack([r[5] for r in rs])
        print(f"trials: {len(res)} in {time.time() - t0:.0f}s", flush=True)
    np.savez_compressed(os.path.join(EVAL, name + ".npz"), **out)
    json.dump([{k: r.get(k) for k in ("id", "engine", "model", "speaker", "cat", "key", "accent", "ph", "cont", "lead")} for r in rows],
              open(os.path.join(EVAL, "test_rows.json"), "w"), ensure_ascii=False)
    print("saved", os.path.join(EVAL, name + ".npz"), flush=True)


# ----------------------------------------------------------------------------------------------
# report
# ----------------------------------------------------------------------------------------------
PRESETS = ("relaxed", "default", "strict")
SYNTHETIC = ("device_voice",)  # synthetic speech; "recorded" is everything else


def wilson(k, n, z=1.96):
    if n == 0:
        return (0.0, 1.0)
    p = k / n
    d = 1 + z * z / n
    c = (p + z * z / (2 * n)) / d
    h = z * np.sqrt(p * (1 - p) / n + z * z / (4 * n * n)) / d
    return (max(0.0, c - h), min(1.0, c + h))


def load(model_path):
    name = os.path.basename(model_path).replace(".wwm", "")
    z = dict(np.load(os.path.join(EVAL, name + ".npz")))
    rows = json.load(open(os.path.join(EVAL, "test_rows.json")))
    blob = open(model_path, "rb").read()
    return z, rows, list(blob[12:15]), blob[15], len(blob)


def neg_table(z, thresholds):
    out = {}
    kinds = sorted(set(z["neg_kind"].tolist()))
    ends = np.cumsum(z["neg_len"])
    starts = ends - z["neg_len"]
    for k in kinds + ["recorded", "all"]:
        sel = (np.ones(len(ends), bool) if k == "all" else ~np.isin(z["neg_kind"], SYNTHETIC) if k == "recorded"
               else z["neg_kind"] == k)
        sc = np.concatenate([z["neg_scores"][a:b] for a, b in zip(starts[sel], ends[sel])])
        lens = z["neg_len"][sel]
        hours = len(sc) / 50 / 3600
        fa = [len(C.fires(sc, t, seg_lens=lens)) for t in thresholds]
        out[k] = dict(hours=hours, fa=fa, per_hour=[f / hours for f in fa], duty=float(z["neg_open"][sel].sum() / max(1, lens.sum())))
    return out


def group_rate(scores, groups, thresholds):
    out = {}
    for g in sorted(set(groups)):
        sel = np.array([x == g for x in groups])
        n = int(sel.sum())
        out[g] = dict(n=n, det=[float((scores[sel] >= t).mean()) for t in thresholds])
    return out


def report(model_path):
    z, rows, thr, smooth, size = load(model_path)
    R = dict(model=os.path.basename(model_path), bytes=size, thresholds=dict(zip(PRESETS, thr)), smooth=smooth)
    R["neg"] = neg_table(z, thr)
    # positives
    prow = z["pos_row"]
    cond = z["pos_cond"].astype(str)
    sc = z["pos_score"]
    R["pos_by_cond"] = group_rate(sc, cond.tolist(), thr)
    accent = np.array([rows[i]["accent"] for i in prow])
    engine = np.array([("kokoro" if rows[i]["engine"] == "kokoro" else "piper-heldout") for i in prow])
    emb = np.array([("embedded" if (rows[i].get("cont") or rows[i].get("lead")) else "isolated") for i in prow])
    nohey = np.array([("no onset (ey grok)" if rows[i]["key"].endswith("nohey_h") or (rows[i].get("ph") or "").lstrip("ˈ").startswith(("e", "ɛ", "э")) else "with h/x") for i in prow])
    ge10 = np.isin(cond, ["clean", "snr20", "snr10"])
    for name, arr in (("accent", accent), ("engine", engine), ("embedding", emb), ("onset", nohey)):
        R[f"pos_by_{name}_ge10dB"] = group_rate(sc[ge10], arr[ge10].tolist(), thr)
        low = np.isin(cond, ["snr5", "snr0"])
        R[f"pos_by_{name}_0-5dB"] = group_rate(sc[low], arr[low].tolist(), thr)
    R["pos_ge10dB"] = dict(n=int(ge10.sum()), det=[float((sc[ge10] >= t).mean()) for t in thr])
    noise = z["pos_noise"].astype(str)
    for c in ("snr10", "snr0"):
        m = cond == c
        R[f"pos_by_noise_{c}"] = group_rate(sc[m], noise[m].tolist(), thr)
    # latency at the default threshold: first frame of the slice at or above it (slice starts 0.4 s before the end)
    sl = z["pos_slice"]
    aligned = np.array([rows[i].get("engine") != "kokoro" for i in prow]) & ge10
    lat = []
    for s in sl[aligned]:
        idx = np.nonzero(s >= thr[1])[0]
        if len(idx):
            lat.append(idx[0] * 0.02 - 0.4)
    lat = np.array(lat)
    R["latency_default"] = dict(n=len(lat), median=float(np.median(lat)), p90=float(np.quantile(lat, 0.9)), p99=float(np.quantile(lat, 0.99)),
                                early=float((lat < -0.05).mean()), within_300ms=float((lat <= 0.3).mean()))
    R["pos_pre_fa"] = [float((z["pos_pre"] >= t).mean()) for t in thr]
    # confusables
    crow = z["conf_row"]
    ccond = z["conf_cond"].astype(str)
    csc = z["conf_score"]
    cat = np.array([rows[i]["cat"] for i in crow])
    key = np.array([rows[i]["key"] for i in crow])
    fam = np.array([rows[i]["accent"] for i in crow])
    conf = {}
    for k in sorted(set(key[cat == "conf"].tolist())):
        m = (key == k) & (cat == "conf")
        conf[k] = dict(n=int(m.sum()), clean=[float((csc[m & (ccond == "clean")] >= t).mean()) for t in thr],
                       noisy=[float((csc[m & (ccond == "snr10")] >= t).mean()) for t in thr], all=[float((csc[m] >= t).mean()) for t in thr])
    R["conf"] = conf
    m = cat == "conf"
    R["conf_all"] = dict(n=int(m.sum()), rate=[float((csc[m] >= t).mean()) for t in thr])
    R["conf_by_accent"] = group_rate(csc[m], fam[m].tolist(), thr)
    tol = {}
    for k in sorted(set(key[cat == "tol"].tolist())):
        mm = (key == k) & (cat == "tol")
        tol[k] = dict(n=int(mm.sum()), all=[float((csc[mm] >= t).mean()) for t in thr])
    R["tol"] = tol
    # DET sweep
    det = []
    ends = np.cumsum(z["neg_len"])
    hours = len(z["neg_scores"]) / 50 / 3600
    low = np.isin(cond, ["snr5", "snr0"])
    for t in list(range(16, 250, 8)) + [250, 254]:
        fa = len(C.fires(z["neg_scores"], t, seg_lens=z["neg_len"])) / hours
        det.append(dict(thr=t, fa_per_hour=fa, frr_ge10=float(1 - (sc[ge10] >= t).mean()), frr_0_5=float(1 - (sc[low] >= t).mean()),
                        conf=float((csc[m] >= t).mean())))
    R["det"] = det
    R["trial_duty"] = float(z["pos_open"].sum() / max(1, z["pos_frames"].sum()))
    return R


def pct(x):
    return f"{100 * x:.1f}"


def to_markdown(R, brief=False):
    thr = R["thresholds"]
    L = []
    L.append(f"### Model `{R['model']}` ({R['bytes']} bytes)\n")
    L.append(f"Thresholds (chosen on validation data): relaxed {thr['relaxed']}, default {thr['default']}, strict {thr['strict']}; smoothing {R['smooth']} steps.\n")
    L.append("**False accepts on held-out negative audio** (count and per hour)\n")
    L.append("| Audio | hours | relaxed | default | strict | net duty |")
    L.append("|---|---|---|---|---|---|")
    for k, v in R["neg"].items():
        cells = " | ".join(f"{f} ({p:.2f}/h)" for f, p in zip(v["fa"], v["per_hour"]))
        L.append(f"| {k} | {v['hours']:.2f} | {cells} | {pct(v['duty'])} % |")
    L.append("\n**Detection rate on held-out voices** (percent; false-reject rate = 100 - value)\n")
    L.append("| Condition | trials | relaxed | default | strict |")
    L.append("|---|---|---|---|---|")
    order = ["clean", "snr20", "snr10", "snr5", "snr0", "dist0.3", "dist1.0", "dist2.0", "dist4.0"]
    names = dict(clean="clean, close", snr20="SNR 20 dB", snr10="SNR 10 dB", snr5="SNR 5 dB", snr0="SNR 0 dB",
                 **{f"dist{d}": f"{d} m (simulated room, SNR 20 dB)" for d in ("0.3", "1.0", "2.0", "4.0")})
    for c in order:
        if c in R["pos_by_cond"]:
            v = R["pos_by_cond"][c]
            L.append(f"| {names[c]} | {v['n']} | " + " | ".join(pct(d) for d in v["det"]) + " |")
    v = R["pos_ge10dB"]
    L.append(f"| **all at >= 10 dB (clean, 20, 10)** | {v['n']} | " + " | ".join(f"**{pct(d)}**" for d in v["det"]) + " |")
    for title, key in (("accent / voice group", "accent"), ("engine", "engine"), ("isolated vs inside a sentence", "embedding"), ("onset", "onset")):
        L.append(f"\nBy {title} (>= 10 dB conditions | 0-5 dB conditions), default threshold:\n")
        L.append("| Group | trials | detection >= 10 dB | detection 0-5 dB |")
        L.append("|---|---|---|---|")
        hi, lo = R[f"pos_by_{key}_ge10dB"], R[f"pos_by_{key}_0-5dB"]
        for g in hi:
            L.append(f"| {g} | {hi[g]['n']} | {pct(hi[g]['det'][1])} | {pct(lo[g]['det'][1]) if g in lo else '-'} |")
    L.append("\nBy background type, default threshold (detection %):\n")
    L.append("| Background | SNR 10 dB | SNR 0 dB |")
    L.append("|---|---|---|")
    for g in R["pos_by_noise_snr10"]:
        a, b = R["pos_by_noise_snr10"][g], R["pos_by_noise_snr0"].get(g)
        L.append(f"| {g} | {pct(a['det'][1])} ({a['n']}) | {pct(b['det'][1]) if b else '-'} |")
    lt = R["latency_default"]
    L.append(f"\nLatency at the default threshold (aligned Piper voices, >= 10 dB, {lt['n']} detections): median {lt['median'] * 1000:.0f} ms after the end of the /k/, "
             f"90 % within {lt['p90'] * 1000:.0f} ms, 99 % within {lt['p99'] * 1000:.0f} ms; {pct(lt['within_300ms'])} % within 300 ms; "
             f"{pct(lt['early'])} % fire more than 50 ms before the phrase end.\n")
    ca = R["conf_all"]
    L.append(f"**Confusables** ({ca['n']} trials over {len(R['conf'])} phrases): triggered {pct(ca['rate'][0])} / {pct(ca['rate'][1])} / {pct(ca['rate'][2])} % (relaxed/default/strict).\n")
    L.append("By voice group (default): " + ", ".join(f"{g} {pct(v['det'][1])} % (n={v['n']})" for g, v in R["conf_by_accent"].items()) + "\n")
    items = sorted(R["conf"].items(), key=lambda kv: -kv[1]["all"][1])
    show = items[:25] if brief else items
    L.append("| Phrase | n | clean: relaxed | default | strict | SNR 10 dB: default |")
    L.append("|---|---|---|---|---|---|")
    for k, v in show:
        L.append(f"| {k} | {v['n']} | {pct(v['clean'][0])} | {pct(v['clean'][1])} | {pct(v['clean'][2])} | {pct(v['noisy'][1])} |")
    if brief:
        zero = sum(1 for _, v in items if v["all"][1] == 0)
        L.append(f"\n({len(items) - len(show)} more phrases below these; {zero} of {len(items)} never triggered at the default threshold.)")
    L.append("\n**Tolerated phrases** (not counted as errors either way), trigger rate at the default threshold: "
             + ", ".join(f"{k} {pct(v['all'][1])} % (n={v['n']})" for k, v in R["tol"].items()) + "\n")
    L.append("**DET sweep** (false accepts per hour over all negative audio vs false rejects)\n")
    L.append("| threshold | FA/h | FRR >= 10 dB | FRR 0-5 dB | confusables triggered |")
    L.append("|---|---|---|---|---|")
    for d in R["det"][:: (2 if brief else 1)]:
        mark = " <- " + ",".join(n for n, t in thr.items() if abs(t - d["thr"]) < 4) if any(abs(t - d["thr"]) < 4 for t in thr.values()) else ""
        L.append(f"| {d['thr']}{mark} | {d['fa_per_hour']:.2f} | {pct(d['frr_ge10'])} % | {pct(d['frr_0_5'])} % | {pct(d['conf'])} % |")
    return "\n".join(L) + "\n"


# ----------------------------------------------------------------------------------------------
# slice
# ----------------------------------------------------------------------------------------------
def write_slice(a):
    global scores_of
    blob = open(a.model, "rb").read()
    thr = blob[13]
    rows = W.load_rows("test")
    _init(blob, rows)
    M = _model
    os.makedirs(a.out, exist_ok=True)
    manifest = []
    exp = {}
    mismatches = 0

    def add(name, label, pcm, end=None):
        nonlocal mismatches
        path = os.path.join(a.out, name + ".wav")
        os.makedirs(os.path.dirname(path), exist_ok=True)
        sf.write(path, pcm, SR, subtype="PCM_16")
        dets, tr = M.detect(pcm, threshold=0, gate=True)
        ref = C.fires(tr["score"], thr)
        if len(ref) != len(dets):
            mismatches += 1
        if label == "positive":
            hits = sum(1 for d in dets if -1.5 < d / SR - end <= 0.6)
        else:
            hits = len(dets)
        e = exp.setdefault(label, dict(files=0, files_detected=0, detections=0))
        e["files"] += 1
        e["detections"] += hits
        e["files_detected"] += int(hits > 0)
        manifest.append(f"{name}.wav\t{label}" + (f"\tend={end:.3f}" if end is not None else ""))

    # negatives: rendered exactly as by `run` (same seeds), keeping the audio
    plain = scores_of
    keep = {}
    scores_of = lambda pcm: (keep.__setitem__("pcm", pcm), plain(pcm))[1]  # noqa: E731
    for i, task in enumerate(neg_tasks(rows, False)[:: a.neg_every]):
        render_neg(task)
        add(f"negative/{task[0]}_{task[1]:04d}", "negative", keep["pcm"])
    pos = [i for i, r in enumerate(rows) if r["cat"] == "pos" and r.get("t1") is not None]
    rng = np.random.default_rng(3)
    for n, i in enumerate(rng.choice(pos, a.pos, replace=False)):
        cond = "clean" if n % 2 == 0 else "snr10"
        row = prep_row(rows[i])
        r2 = np.random.default_rng(seed_of("pos", row["id"], cond))
        kw = dict(ctx=1.5, u_hi=1.3, extras=False, speed=False)
        pcm, t_end, info = _scene.render(row, r2, clean=True, **kw) if cond == "clean" else _scene.render(row, r2, snr_db=10.0, **kw)
        add(f"positive/{cond}_{n:04d}", "positive", pcm, end=info["ctx"] + t_end)
    conf = [i for i, r in enumerate(rows) if r["cat"] == "conf"]
    for n, i in enumerate(rng.choice(conf, a.conf, replace=False)):
        row = rows[i]
        r2 = np.random.default_rng(seed_of("conf", row["id"], "clean"))
        pcm, _, _ = _scene.render(row, r2, clean=True, ctx=1.5, u_hi=1.3, extras=False, speed=False)
        key = row["key"].replace("t:", "").replace(":", "_").replace(" ", "_").replace(">", "-").replace("/", "_")
        add(f"confusable/{n:04d}_{key}", f"confusable:{key}", pcm)
    open(os.path.join(a.out, "manifest.tsv"), "w").write("\n".join(manifest) + "\n")
    summary = dict(model=os.path.basename(a.model), threshold=int(thr), labels=exp, decision_logic_mismatches=mismatches)
    # collapse the confusables for the summary line
    c = [v for k, v in exp.items() if k.startswith("confusable")]
    summary["confusable_total"] = dict(files=sum(v["files"] for v in c), files_detected=sum(v["files_detected"] for v in c))
    json.dump(summary, open(os.path.join(a.out, "expected.json"), "w"), indent=1, ensure_ascii=False)
    neg = exp.get("negative", {})
    print(f"wrote {len(manifest)} files to {a.out}; positives {exp['positive']['files_detected']}/{exp['positive']['files']}, "
          f"negatives {neg.get('detections')} detections in {neg.get('files')} files, confusables {summary['confusable_total']}; "
          f"NumPy decision logic vs detector: {mismatches} files differ")
    if mismatches:
        sys.exit("the NumPy decision logic disagrees with the detector")


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = ap.add_subparsers(dest="cmd", required=True)
    p = sub.add_parser("run", help="run the held-out evaluation")
    p.add_argument("model")
    p.add_argument("--workers", type=int, default=7)
    p.add_argument("--quick", action="store_true", help="every 8th negative segment, every 6th trial")
    p = sub.add_parser("report", help="tables from a run")
    p.add_argument("model")
    p.add_argument("--md", default="")
    p.add_argument("--json", default="")
    p.add_argument("--brief", action="store_true")
    p = sub.add_parser("slice", help="a slice of the evaluation as WAV files for the Rust tests")
    p.add_argument("model")
    p.add_argument("--out", default=os.path.join(DATA, "evalset"))
    p.add_argument("--neg-every", type=int, default=25)
    p.add_argument("--pos", type=int, default=300)
    p.add_argument("--conf", type=int, default=400)
    a = ap.parse_args()
    if a.cmd == "run":
        run(a)
    elif a.cmd == "report":
        R = report(a.model)
        md = to_markdown(R, a.brief)
        if a.md:
            open(a.md, "w").write(md)
        else:
            print(md)
        if a.json:
            json.dump(R, open(a.json, "w"), indent=1)
    else:
        write_slice(a)


if __name__ == "__main__":
    main()
