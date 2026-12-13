#!/usr/bin/env python3
"""Bulk negative audio -> augmented device features (int8, 50 frames/s).

The bulk corpora (100 h of read speech, 100 h of MUSAN) are streamed from the network, augmented
(room, background, microphone, level) and reduced to features in one pass; their audio never
touches the disk. Output per source: feat/neg_<name>.npy ([frames, 32] int8) and a JSON with the
segment boundaries (training windows never straddle two segments).

usage: negatives.py ls100 | musan | fleurs_ru | local ...  [--workers 6]

  ls100      LibriSpeech train-clean-100 (stream, 6.3 GB)            -> neg_ls100
  musan      MUSAN (stream, 11 GB): music -> neg_musan_music, speech -> neg_musan_speech,
             noise -> neg_musan_noise and audio packs musan_noise_{train,test} (hash split 3:1)
  fleurs_ru  FLEURS Russian train split (stream)                      -> neg_fleurs_ru
  local      dev-clean, the *_train packs, the TTS sentences (train)  -> neg_<pack>
"""
import glob
import hashlib
import io
import json
import multiprocessing as mp
import os
import sys
import tarfile
import threading
import time
import urllib.request

import numpy as np
import soundfile as sf

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import augment as A  # noqa: E402
import common as C  # noqa: E402
import device  # noqa: E402
from common import DATA, FEAT, RAW, SR  # noqa: E402

SEG = 30 * SR

_bank = None
_rirs = None


def _init():
    global _bank, _rirs
    _bank = A.NoiseBank("train")
    _rirs = A.mit_rirs("train") + A.simulated_rirs("train")
    device.lib()


def augment_bulk(x, rng, kind):
    """One segment of negative audio through a random channel -> int16."""
    if kind == "speech":
        if rng.random() < 0.35:
            x = A.apply_rir(x, _rirs[rng.integers(len(_rirs))]["h"])
        ref = A.active_rms(x)
        if rng.random() < 0.4:
            n, _ = _bank.sample(rng, len(x))
            x = A.mix_at_snr(x, n, rng.uniform(0.0, 25.0), ref)
        return A.finish(x, rng, ref_rms=ref)
    if rng.random() < 0.3:
        x = A.apply_rir(x, _rirs[rng.integers(len(_rirs))]["h"])
    return A.finish(x, rng, level_db=rng.uniform(-50.0, -12.0))


def work(task):
    seed, kind, blobs = task
    rng = np.random.default_rng(seed)
    parts = []
    for b in blobs:
        if isinstance(b, np.ndarray):
            parts.append(b)
            continue
        try:
            x, sr = sf.read(io.BytesIO(b), dtype="float32")
        except Exception:
            continue
        x = C.to_mono16k(x, sr)
        m = float(np.abs(x).max()) if len(x) else 0.0
        if m > 1e-4:
            parts.append(x / m * 0.5)
    out = []
    if not parts:
        return kind, out
    x = np.concatenate(parts)
    for i in range(0, len(x), SEG):
        seg = x[i : i + SEG]
        if len(seg) < 2 * SR:
            continue
        pcm = augment_bulk(seg, rng, kind)
        out.append(device.features(pcm))
    return kind, out


class Sink:
    def __init__(self, name):
        self.name = name
        self.chunks = []
        self.frames = 0
        self.segs = [0]

    def add(self, feats):
        self.chunks.append(feats)
        self.frames += len(feats)
        self.segs.append(self.frames)

    def save(self):
        if not self.chunks:
            return
        os.makedirs(FEAT, exist_ok=True)
        np.save(os.path.join(FEAT, f"neg_{self.name}.npy"), np.concatenate(self.chunks))
        json.dump(dict(frames=self.frames, hours=self.frames / 50 / 3600, segs=self.segs), open(os.path.join(FEAT, f"neg_{self.name}.json"), "w"))
        print(f"saved neg_{self.name}: {self.frames / 50 / 3600:.2f} h", flush=True)


def run(tasks, sinks, workers):
    """tasks: iterator of (kind, sink name, list of blobs/arrays). Bounded in-flight work."""
    sem = threading.BoundedSemaphore(workers * 3)
    lock = threading.Lock()
    t0 = time.time()
    done = [0]

    def cb_factory(sink):
        def cb(res):
            _kind, feats = res
            with lock:
                for f in feats:
                    sinks[sink].add(f)
                done[0] += 1
                if done[0] % 200 == 0:
                    tot = sum(s.frames for s in sinks.values()) / 50 / 3600
                    print(f"{time.time() - t0:6.0f}s {done[0]} tasks, {tot:.1f} h", flush=True)
            sem.release()

        return cb

    def err(e):
        print("task failed:", repr(e), flush=True)
        sem.release()

    with mp.Pool(workers, initializer=_init) as pool:
        for i, (kind, sink, blobs) in enumerate(tasks):
            sem.acquire()
            seed = int.from_bytes(hashlib.sha256(f"{sink}|{i}".encode()).digest()[:8], "little")
            pool.apply_async(work, ((seed, kind, blobs),), callback=cb_factory(sink), error_callback=err)
        pool.close()
        pool.join()
    for s in sinks.values():
        s.save()


def tar_members(url, suffixes):
    resp = urllib.request.urlopen(url)
    tf = tarfile.open(fileobj=resp, mode="r|*")
    for m in tf:
        if m.isfile() and m.name.endswith(suffixes):
            yield m.name, tf.extractfile(m).read()


def batched(items, kind, sink, max_bytes=3_000_000):
    batch, size = [], 0
    for _name, data in items:
        batch.append(data)
        size += len(data)
        if size >= max_bytes:
            yield kind, sink, batch
            batch, size = [], 0
    if batch:
        yield kind, sink, batch


def src_ls100():
    url = os.environ.get("OPENSLR", "https://www.openslr.org/resources") + "/12/train-clean-100.tar.gz"
    return batched(tar_members(url, (".flac",)), "speech", "ls100"), ["ls100"]


def src_fleurs_ru():
    url = "https://huggingface.co/datasets/google/fleurs/resolve/main/data/ru_ru/audio/train.tar.gz"
    return batched(tar_members(url, (".wav",)), "speech", "fleurs_ru", 6_000_000), ["fleurs_ru"]


def src_musan():
    url = os.environ.get("OPENSLR", "https://www.openslr.org/resources") + "/17/musan.tar.gz"
    writers = {"train": C.PackWriter("musan_noise_train"), "test": C.PackWriter("musan_noise_test")}

    def gen():
        for name, data in tar_members(url, (".wav",)):
            parts = name.split("/")
            top = parts[1] if len(parts) > 2 else ""
            if top == "noise":
                h = int(hashlib.md5(os.path.basename(name).encode()).hexdigest(), 16) % 4
                x, sr = sf.read(io.BytesIO(data), dtype="float32")
                x = C.to_mono16k(x, sr)
                m = float(np.abs(x).max()) if len(x) else 0.0
                if m < 1e-4 or len(x) < SR // 2:
                    continue
                x = x / m * 0.5
                split = "test" if h == 0 else "train"
                writers[split].add(C.to_pcm(x[: 60 * SR]), id=os.path.basename(name))
                if split == "train":
                    yield "noise", "musan_noise", [x]
            elif top == "music":
                yield "music", "musan_music", [data]
            elif top == "speech":
                yield "speech", "musan_speech", [data]
        for k, w in writers.items():
            print("musan_noise", k, len(w.rows), "files", round(w.close(), 2), "h", flush=True)

    return gen(), ["musan_noise", "musan_music", "musan_speech"]


def src_local():
    def gen():
        files = sorted(glob.glob(os.path.join(RAW, "librispeech", "dev-clean", "*", "*", "*.flac")))
        for rep in range(2):
            for i in range(0, len(files), 25):
                yield "speech", "ls_dev_clean", [open(f, "rb").read() for f in files[i : i + 25]]
        for name, kind, reps in (("gtzan_train", "music", 3), ("esc50_train", "noise", 3), ("demand_train", "noise", 3),
                                 ("ami_train", "speech", 2), ("fleurs_ru_train", "speech", 3), ("musan_noise_train", "noise", 1)):
            if not C.pack_exists(name):
                print("missing pack", name, flush=True)
                continue
            p = C.Pack(name)
            for rep in range(reps):
                acc, n = [], 0
                for r in p.rows:
                    for off in range(0, r["n"], 60 * SR):
                        x = p.read_range(r["offset"] + off, min(60 * SR, r["n"] - off)).astype(np.float32) / 32768.0
                        acc.append(x)
                        n += len(x)
                        if n >= 60 * SR:
                            yield kind, name, acc
                            acc, n = [], 0
                if acc:
                    yield kind, name, acc
        # the device's own voice: TTS sentences of the training voices
        rows = []
        for j in sorted(glob.glob(os.path.join(DATA, "tts_out", "*", "*.train.*.jsonl"))):
            rows += [json.loads(line) for line in open(j)]
        rows = [r for r in rows if r["cat"] == "sent"]
        rng = np.random.default_rng(7)
        for rep in range(3):
            order = rng.permutation(len(rows))
            acc, n = [], 0
            for i in order:
                r = rows[i]
                x, _ = sf.read(os.path.join(DATA, "tts_out", r["shard"]), start=r["offset"], frames=r["n"], dtype="float32")
                acc += [x, np.zeros(int(rng.uniform(0.1, 1.0) * SR), dtype=np.float32)]
                n += len(x)
                if n >= 40 * SR:
                    yield "speech", "tts_sent", acc
                    acc, n = [], 0
            if acc:
                yield "speech", "tts_sent", acc

    return gen(), ["ls_dev_clean", "gtzan_train", "esc50_train", "demand_train", "ami_train", "fleurs_ru_train", "musan_noise_train", "tts_sent"]


if __name__ == "__main__":
    import argparse

    ap = argparse.ArgumentParser()
    ap.add_argument("sources", nargs="+", choices=["ls100", "musan", "fleurs_ru", "local"])
    ap.add_argument("--workers", type=int, default=6)
    ns = ap.parse_args()
    args, workers = ns.sources, ns.workers
    for a in args:
        tasks, names = dict(ls100=src_ls100, musan=src_musan, fleurs_ru=src_fleurs_ru, local=src_local)[a]()
        run(tasks, {n: Sink(n) for n in names}, workers)
