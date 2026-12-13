#!/usr/bin/env python3
"""Turn the downloaded corpora into compact 16 kHz FLAC packs (and delete the originals with
--rm). Sources that are only needed in bulk are streamed from the network straight into a
pack, never touching the disk in their original form.

usage: pack.py [--rm] esc50|fleurs|demand|gtzan|ami ...

Train/test split of every corpus is fixed here:
  esc50      folds 1-4 train, fold 5 test
  fleurs ru  dev -> train, test -> test
  demand     DLIVING, PCAFETER, TMETRO, OHALLWAY -> test; the other ten -> train (channel 1 only)
  gtzan      per genre: tracks 00-24 train (noise bed / negatives), 50-74 test
  ami        ES2002a ES2003b IS1000a TS3005a ES2005c IS1001b train; ES2011a IS1008a TS3003a EN2002a ES2013c test
  musan      noise files (negatives.py musan): a hash of the name puts a quarter in test
"""
import csv
import glob
import io
import os
import shutil
import sys
import tarfile
import urllib.request

import numpy as np
import soundfile as sf

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import common as C  # noqa: E402
from common import RAW  # noqa: E402

RM = "--rm" in sys.argv


def norm_peak(x, peak=0.5):
    m = float(np.abs(x).max()) if len(x) else 0.0
    return x if m < 1e-6 else x * (peak / m)


def do_esc50():
    meta = list(csv.DictReader(open(os.path.join(RAW, "esc50", "meta", "esc50.csv"))))
    for split, folds in (("train", "1234"), ("test", "5")):
        w = C.PackWriter("esc50_" + split)
        for r in meta:
            if r["fold"] in folds:
                x, sr = sf.read(os.path.join(RAW, "esc50", "audio", r["filename"]), dtype="float32")
                x = C.to_mono16k(x, sr)
                # many clips are padded with digital silence: trim it
                nz = np.nonzero(np.abs(x) > 1e-4)[0]
                if len(nz) < 800:
                    continue
                x = x[max(0, nz[0] - 160) : nz[-1] + 160]
                w.add(C.to_pcm(norm_peak(x)), id=r["filename"], label=r["category"])
        print("esc50", split, len(w.rows), "clips", round(w.close(), 2), "h")
    if RM:
        shutil.rmtree(os.path.join(RAW, "esc50"))


def do_fleurs():
    for part, split in (("dev", "train"), ("test", "test")):
        w = C.PackWriter("fleurs_ru_" + split)
        for f in sorted(glob.glob(os.path.join(RAW, "fleurs", "ru_ru", part, "*.wav"))):
            try:
                x, sr = sf.read(f, dtype="float32")
            except Exception:
                continue  # truncated last file of an interrupted download
            w.add(C.to_pcm(norm_peak(C.to_mono16k(x, sr))), id=os.path.basename(f))
        print("fleurs_ru", split, len(w.rows), "clips", round(w.close(), 2), "h")
    if RM:
        shutil.rmtree(os.path.join(RAW, "fleurs"))


def do_demand():
    test_envs = {"DLIVING", "PCAFETER", "TMETRO", "OHALLWAY"}
    ws = {"train": C.PackWriter("demand_train"), "test": C.PackWriter("demand_test")}
    for d in sorted(glob.glob(os.path.join(RAW, "demand", "*"))):
        env = os.path.basename(d)
        f = os.path.join(d, "ch01.wav")
        if not os.path.exists(f):
            continue
        x, sr = sf.read(f, dtype="float32")
        ws["test" if env in test_envs else "train"].add(C.to_pcm(norm_peak(C.to_mono16k(x, sr))), id=env, label=env)
    for k, w in ws.items():
        print("demand", k, len(w.rows), "envs", round(w.close(), 2), "h")
    if RM:
        shutil.rmtree(os.path.join(RAW, "demand"))


def stream_tar(url):
    resp = urllib.request.urlopen(url)
    tf = tarfile.open(fileobj=resp, mode="r|*")
    for m in tf:
        if m.isfile():
            yield m.name, tf.extractfile(m).read()


def do_gtzan():
    ws = {"train": C.PackWriter("gtzan_train"), "test": C.PackWriter("gtzan_test")}
    url = "https://huggingface.co/datasets/marsyas/gtzan/resolve/main/data/genres.tar.gz"
    for name, data in stream_tar(url):
        if not name.endswith(".wav"):
            continue
        base = os.path.basename(name)  # blues.00000.wav
        if base.startswith("."):
            continue
        idx = int(base.split(".")[1])
        split = "train" if idx < 25 else "test" if 50 <= idx < 75 else None
        if split is None:
            continue
        try:
            x, sr = sf.read(io.BytesIO(data), dtype="float32")
        except Exception:
            continue
        ws[split].add(C.to_pcm(norm_peak(C.to_mono16k(x, sr))), id=base, label=base.split(".")[0])
    for k, w in ws.items():
        print("gtzan", k, len(w.rows), "tracks", round(w.close(), 2), "h")


def do_ami():
    sets = {
        "train": ["ES2002a", "ES2003b", "IS1000a", "TS3005a", "ES2005c", "IS1001b"],
        "test": ["ES2011a", "IS1008a", "TS3003a", "EN2002a", "ES2013c"],
    }
    for split, meetings in sets.items():
        w = C.PackWriter("ami_" + split)
        for m in meetings:
            url = f"https://groups.inf.ed.ac.uk/ami/AMICorpusMirror/amicorpus/{m}/audio/{m}.Mix-Headset.wav"
            try:
                data = urllib.request.urlopen(url).read()
                x, sr = sf.read(io.BytesIO(data), dtype="float32")
            except Exception as e:
                print("ami", m, "failed", e)
                continue
            w.add(C.to_pcm(norm_peak(C.to_mono16k(x, sr), 0.7)), id=m)
        print("ami", split, len(w.rows), "meetings", round(w.close(), 2), "h")


GROUPS = dict(esc50=do_esc50, fleurs=do_fleurs, demand=do_demand, gtzan=do_gtzan, ami=do_ami)

if __name__ == "__main__":
    groups = [a for a in sys.argv[1:] if not a.startswith("--")]
    if not groups or any(g not in GROUPS for g in groups):
        sys.exit(__doc__)
    for g in groups:
        GROUPS[g]()
