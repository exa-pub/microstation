#!/usr/bin/env python3
"""Synthesise positives, confusables, tolerated phrases and long negative sentences.

Every clip is written at 16 kHz into FLAC shards with a JSONL index (one line per clip: engine,
model, speaker, split, category, phrase key, phonemes, synthesis parameters, offset/length in the
shard and -- for positives -- where the wake phrase starts and ends, from the synthesiser's own
phoneme alignment). Seeds derive from (model, speaker, split), so a re-run reproduces the set.

With --accent: the accent voices of voices.py (training only, split "train3"). Every voice says
the phrase through its own grapheme-to-phoneme step; a spelling is used only if the resulting
phonemes are an accepted realisation (phrases.classify), so the label is checked the same way as
everywhere else. Negatives per voice: the two halves alone and "hey <other word>" (far tier).

usage: tts.py [--engine piper|kokoro|all] [--split train|test|all] [--workers 6]
              [--only MODEL_SUBSTRING] [--scale 1.0]
       tts.py --accent [--workers 4] [--pos 110]
output: $WAKEWORD_DATA/tts_out/<engine>/<voice>.<split>.<chunk>.{flac,jsonl}
"""
import argparse
import hashlib
import json
import multiprocessing as mp
import os
import random
import sys
import time

import numpy as np

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import phrases as P  # noqa: E402
import voices as V  # noqa: E402
from common import DATA, RAW, SR  # noqa: E402

OUT = os.path.join(DATA, "tts_out")

# (pos, conf, sentences) per speaker
PLAN_TRAIN = {
    "en_US-libritts_r-medium": (14, 20, 1),
    "en_GB-vctk-medium": (24, 30, 2),
    "en_US-l2arctic-medium": (40, 50, 4),
    "en_US-arctic-medium": (25, 30, 2),
    "en_GB-aru-medium": (25, 30, 2),
    "en_GB-semaine-medium": (40, 50, 4),
    "single": (60, 90, 10),
    "ru": (400, 700, 60),
    "uk_UA-ukrainian_tts-medium": (120, 200, 0),
    "es_ES-sharvard-medium": (100, 160, 0),
    "pl_PL-darkman-medium": (150, 250, 0),
    "it_IT-paola-medium": (150, 250, 0),
}
PLAN_TEST = {
    "en_US-libritts_r-medium": (8, 30, 2),
    "en_GB-vctk-medium": (20, 60, 4),
    "en_US-l2arctic-medium": (40, 100, 6),
    "en_US-arctic-medium": (30, 60, 2),
    "en_GB-aru-medium": (30, 60, 2),
    "single": (60, 240, 20),
    "ru": (300, 600, 60),
    "uk_UA-ukrainian_tts-medium": (100, 150, 0),
    "kokoro-en": (50, 50, 6),
    "kokoro-foreign": (20, 15, 0),
}


def seed_of(*parts):
    return int.from_bytes(hashlib.sha256("|".join(map(str, parts)).encode()).digest()[:8], "little")


def family_of(model):
    if model.startswith("en_GB"):
        return "en-gb"
    if model.startswith("en_"):
        return "en-us"
    return model[:2]


def accent_of(model, speaker):
    if model.startswith("ru_"):
        return "ru"
    if "l2arctic" in model:
        return "en-l2"
    if model.startswith("en_"):
        return "en"
    if model.startswith("kokoro:"):
        v = model.split(":")[1]
        return "en" if v[0] in "ab" else "foreign-voice"
    return "foreign-" + model[:2]


def units():
    """All (engine, model, split, speakers, plan-key) units."""
    out = []
    for m, (n, ho) in V.PIPER_MULTI.items():
        tr = list(range(n if ho is None else ho))
        out.append(("piper", m, "train", tr, m))
        if ho is not None:
            out.append(("piper", m, "test", list(range(ho, n)), m))
    for m in V.PIPER_SINGLE_TRAIN:
        out.append(("piper", m, "train", [None], "single"))
    for m in V.PIPER_SINGLE_HELDOUT:
        out.append(("piper", m, "test", [None], "single"))
    for m in V.PIPER_RU_TRAIN:
        out.append(("piper", m, "train", [None], "ru"))
    for m in V.PIPER_RU_HELDOUT:
        out.append(("piper", m, "test", [None], "ru"))
    for m, (n, ho, _lang) in V.PIPER_FOREIGN.items():
        if m not in PLAN_TRAIN:
            continue
        tr = list(range(n if ho is None else ho)) if n > 1 else [None]
        out.append(("piper", m, "train", tr, m))
        if ho is not None and m in PLAN_TEST:
            out.append(("piper", m, "test", list(range(ho, n)), m))
    for v in V.KOKORO_VOICES:
        out.append(("kokoro", "kokoro:" + v, "test", [None], "kokoro-en" if v[0] in "ab" else "kokoro-foreign"))
    return out


_LS_TEXT = None


def librispeech_sentences():
    global _LS_TEXT
    if _LS_TEXT is None:
        import glob

        _LS_TEXT = []
        for f in sorted(glob.glob(os.path.join(RAW, "librispeech", "dev-clean", "*", "*", "*.trans.txt")))[:60]:
            for line in open(f):
                words = line.strip().split(" ")[1:]
                if 8 <= len(words) <= 28:
                    _LS_TEXT.append(" ".join(words).capitalize() + ".")
    return _LS_TEXT


def plan_items(model, speaker, split, plan_key, scale):
    """The list of things this speaker says: dicts with cat/key and either 'ph' or 'text'."""
    rng = random.Random(seed_of(model, speaker, split))
    plan = (PLAN_TRAIN if split == "train" else PLAN_TEST)[plan_key]
    n_pos, n_conf, n_sent = [int(round(x * scale)) for x in plan]
    fam = "en-us" if model.startswith("kokoro:") and model[7] != "b" else ("en-gb" if model.startswith("kokoro:") else family_of(model))
    textual = model.startswith("uk_")  # character-based voice: no phoneme control
    ru = fam == "ru"
    items = []
    lead, cont = (P.RU_LEAD, P.RU_CONT) if ru else (P.EN_LEAD, P.EN_CONT)
    carriers = fam in ("en-us", "en-gb", "ru")
    for _ in range(n_pos):
        it = dict(cat="pos")
        if textual:
            it.update(text=rng.choice(P.UK_POS_TEXT), key="text")
        else:
            r = rng.random()
            if ru and r < 0.5:
                it.update(text=rng.choice(P.RU_POS_TEXT), key="text")
            elif fam.startswith("en") and r < 0.12:
                it.update(text=rng.choice(P.EN_POS_TEXT), key="text")
            else:
                ph, key = P.positive_phonemes(fam, rng)
                it.update(ph=ph, key=key)
            if carriers:
                r = rng.random()
                if r < 0.30:
                    it["cont"] = rng.choice(cont)
                    it["cont_sep"] = rng.choice([" ", " ", ", "])
                if rng.random() < 0.10:
                    it["lead"] = rng.choice(lead)
        items.append(it)
    # confusables
    if textual:
        conf = [dict(cat="conf", key="t:" + t, text=t) for t in P.UK_CONF_CORE]
    else:
        conf = [dict(cat=("tol" if c == "tol" else "conf"), key=k, ph=ph) for k, ph, c in P.neighbour_phonemes(fam)]
        if fam.startswith("en"):
            conf += [dict(cat="conf", key="t:" + t.lower(), text=t) for t in P.EN_CONF_CORE]
            conf += [dict(cat="tol", key="t:" + t.lower(), text=t) for t in P.EN_TOL_TEXT]
        elif ru:
            conf += [dict(cat="conf", key="t:" + t, text=t) for t in P.RU_CONF_CORE]
    if split == "test":
        start = rng.randrange(len(conf))
        picks = [conf[(start + i) % len(conf)] for i in range(n_conf)]
    else:
        # the closest ones get more weight
        w = []
        for c in conf:
            k = c["key"]
            if c["cat"] == "tol":
                w.append(0.0)  # never trained on
            elif k in ("t:grok", "t:грок", "t:ґрок"):
                w.append(12.0)
            elif k in ("t:hey", "t:хей", "t:эй", "t:grok!", "t:okay grok", "t:hi grok", "t:окей, грок"):
                w.append(5.0)
            elif k.startswith("sub:K") or k.startswith("sub:G") or k.startswith("sub:R"):
                w.append(2.5)
            elif k.startswith("sub:"):
                w.append(1.5)
            else:
                w.append(1.0)
        picks = rng.choices(conf, weights=w, k=n_conf)
    for c in picks:
        it = dict(c)
        if carriers and it["cat"] == "conf" and split == "train":
            if rng.random() < 0.2:
                it["cont"] = rng.choice(cont)
                it["cont_sep"] = rng.choice([" ", ", "])
            if rng.random() < 0.06:
                it["lead"] = rng.choice(lead)
        items.append(it)
    for _ in range(n_sent):
        if ru:
            t = rng.choice(P.RU_SENT)
        else:
            r = rng.random()
            pool = P.EN_SENT_GROK if r < 0.3 else P.EN_SENT_HEY if r < 0.55 else P.EN_SENT_GENERIC if r < 0.75 else librispeech_sentences()
            t = rng.choice(pool)
            if rng.random() < 0.5:
                t = t + " " + rng.choice(P.EN_SENT_GENERIC + P.EN_SENT_GROK + P.EN_SENT_HEY)
        if not P.sentence_is_negative(t):
            continue
        items.append(dict(cat="sent", key="sent", text=t))
    for it in items:
        short = it["cat"] != "sent"
        it["length_scale"] = round(float(np.exp(rng.uniform(np.log(0.85), np.log(1.75)))) if short else rng.uniform(0.9, 1.25), 3)
        it["noise_scale"] = round(rng.uniform(0.35, 0.9), 3)
        it["noise_w"] = round(rng.uniform(0.5, 1.0), 3)
    return items


def resample_to_16k(x, sr):
    if sr == SR:
        return x
    from scipy.signal import resample_poly
    from math import gcd

    g = gcd(SR, sr)
    return resample_poly(x, SR // g, sr // g).astype(np.float32)


def trim_bounds(x, rel=0.02, margin=0.015):
    env = np.abs(x)
    k = 160
    if len(env) < 2 * k:
        return 0, len(x)
    env = np.convolve(env, np.ones(k) / k, mode="same")
    thr = max(rel * env.max(), 1e-4)
    idx = np.nonzero(env > thr)[0]
    if len(idx) == 0:
        return 0, len(x)
    m = int(margin * SR)
    return max(0, idx[0] - m), min(len(x), idx[-1] + m)


class PiperEngine:
    def __init__(self, model):
        import onnxruntime
        from piper_tts import PiperVoice

        so = onnxruntime.SessionOptions
        orig = onnxruntime.SessionOptions

        def one_thread():
            o = orig()
            o.intra_op_num_threads = 1
            o.inter_op_num_threads = 1
            return o

        onnxruntime.SessionOptions = one_thread
        try:
            self.v = PiperVoice.load(os.path.join(DATA, "tts", "piper", model + ".onnx"), include_alignments=True)
        finally:
            onnxruntime.SessionOptions = so
        self.sr = self.v.config.sample_rate
        self.map = self.v.config.phoneme_id_map
        self.phonemic = self.v.config.phoneme_type.name == "ESPEAK"

    def g2p(self, text):
        return "".join("".join(s) + " " for s in self.v.phonemize(text)).strip()

    def synth(self, it, speaker):
        """-> (audio16k float32, phoneme string, t_start, t_end) or None"""
        from piper_tts import SynthesisConfig

        if "ph" in it:
            core = it["ph"]
        else:
            core = self.g2p(it["text"]) if self.phonemic else it["text"]
        # strip trailing punctuation from the core so that the phrase end is the last phoneme
        tail = ""
        while core and core[-1] in ".!?,…":
            tail = core[-1] + tail
            core = core[:-1]
        lead = (self.g2p(it["lead"]).rstrip(".") + ", ") if "lead" in it else ""
        if "cont" in it:
            cont = it["cont_sep"] + self.g2p(it["cont"])
            tail = ""
        else:
            cont = tail
        full = lead + core + cont
        chars = list(full)
        if any(c not in self.map for c in chars):
            return None
        ids = self.v.phonemes_to_ids(chars)
        if len(ids) != 2 * len(chars) + 3:
            return None
        cfg = SynthesisConfig(speaker_id=speaker, length_scale=it["length_scale"], noise_scale=it["noise_scale"], noise_w_scale=it["noise_w"])
        res = self.v.phoneme_ids_to_audio(ids, cfg, include_alignments=True)
        audio, al = res if isinstance(res, tuple) else (res, None)
        audio = np.asarray(audio, dtype=np.float32).reshape(-1)
        t0 = t1 = None
        if al is not None and len(al) == len(ids):
            cum = np.concatenate([[0], np.cumsum(al)]) / self.sr
            a = 2 + 2 * len(lead)  # ids before the first phoneme of the core
            b = 2 + 2 * (len(lead) + len(core))  # through the pad after the last phoneme of the core
            t0, t1 = float(cum[a]), float(cum[b])
        return resample_to_16k(audio, self.sr), (full if self.phonemic else it.get("text", full)), t0, t1


class KokoroEngine:
    def __init__(self, model):
        import onnxruntime
        from kokoro_onnx import Kokoro

        so = onnxruntime.SessionOptions()
        so.intra_op_num_threads = 2
        sess = onnxruntime.InferenceSession(os.path.join(DATA, "tts", "kokoro", "kokoro-v1.0.onnx"), so, providers=["CPUExecutionProvider"])
        self.k = Kokoro.from_session(sess, os.path.join(DATA, "tts", "kokoro", "voices-v1.0.bin"))
        self.voice = model.split(":")[1]
        self.lang = "en-gb" if self.voice[0] == "b" else "en-us"
        self.vocab = set(self.k.tokenizer.vocab.keys()) if hasattr(self.k.tokenizer, "vocab") else None

    def g2p(self, text):
        return self.k.tokenizer.phonemize(text, self.lang)

    def synth(self, it, speaker):
        core = it["ph"] if "ph" in it else self.g2p(it["text"])
        lead = (self.g2p(it["lead"]).rstrip(".") + ", ") if "lead" in it else ""
        cont = (it["cont_sep"] + self.g2p(it["cont"])) if "cont" in it else ""
        full = lead + core + cont
        if self.vocab is not None and any(c not in self.vocab for c in full):
            return None
        speed = float(np.clip(1.0 / it["length_scale"], 0.6, 1.5))
        audio, sr = self.k.create(full, voice=self.voice, speed=speed, is_phonemes=True, trim=True)
        return resample_to_16k(np.asarray(audio, dtype=np.float32), sr), full, None, None


def run_unit(args):
    engine, model, split, speakers, plan_key, chunk, scale = args
    import soundfile as sf

    name = f"{model.replace(':', '_')}.{split}.{chunk:03d}"
    odir = os.path.join(OUT, engine)
    os.makedirs(odir, exist_ok=True)
    jpath = os.path.join(odir, name + ".jsonl")
    if os.path.exists(jpath):
        return name, 0, 0.0
    t_begin = time.time()
    eng = PiperEngine(model) if engine == "piper" else KokoroEngine(model)
    rows = []
    pos = 0
    gap = np.zeros(int(0.05 * SR), dtype=np.int16)
    with sf.SoundFile(os.path.join(odir, name + ".flac.part"), "w", SR, 1, format="FLAC", subtype="PCM_16") as f:
        for spk in speakers:
            for i, it in enumerate(plan_items(model, spk, split, plan_key, scale)):
                try:
                    res = eng.synth(it, spk)
                except Exception as e:  # a voice that cannot say this; skip
                    res = None
                if res is None:
                    continue
                audio, ph, t0, t1 = res
                cat = it["cat"]
                # the label follows the phonemes actually spoken (carriers excluded)
                if cat != "sent":
                    core = it["ph"] if "ph" in it else (eng.g2p(it["text"]) if getattr(eng, "phonemic", True) else None)
                    if core is not None:
                        c = P.classify(core)
                        if cat == "pos" and c != "pos":
                            continue
                        if cat in ("conf", "tol") and c == "pos":
                            continue  # a "confusable" that this voice pronounces as the phrase
                        if cat == "conf" and c == "tol":
                            cat = "tol"
                a, b = trim_bounds(audio)
                if t0 is not None:
                    a = min(a, int(t0 * SR))
                    b = max(b, min(len(audio), int(t1 * SR) + 160))
                clip = audio[a:b]
                peak = float(np.abs(clip).max()) if len(clip) else 0.0
                dur = len(clip) / SR
                if peak < 1e-3 or dur < 0.15 or dur > 20:
                    continue
                if cat in ("pos", "tol") and t0 is not None:
                    pd = t1 - t0
                    if pd < 0.3 or pd > 1.5:
                        continue
                pcm = np.clip(clip / peak * 0.6 * 32767.0, -32768, 32767).astype(np.int16)
                f.write(pcm)
                f.write(gap)
                row = dict(
                    id=f"{name}/{len(rows)}", engine=engine, model=model, speaker=spk, split=split, cat=cat, key=it["key"],
                    accent=accent_of(model, spk), ph=ph, text=it.get("text"), lead=it.get("lead"), cont=it.get("cont"),
                    length_scale=it["length_scale"], noise_scale=it["noise_scale"], noise_w=it["noise_w"],
                    shard=f"{engine}/{name}.flac", offset=pos, n=len(pcm),
                )
                if t0 is not None:
                    row["t0"] = round(t0 - a / SR, 4)
                    row["t1"] = round(t1 - a / SR, 4)
                rows.append(row)
                pos += len(pcm) + len(gap)
    os.rename(os.path.join(odir, name + ".flac.part"), os.path.join(odir, name + ".flac"))
    with open(jpath + ".part", "w") as jf:
        for r in rows:
            jf.write(json.dumps(r, ensure_ascii=False) + "\n")
    os.rename(jpath + ".part", jpath)
    return name, len(rows), time.time() - t_begin


# --accent: spellings to try for the two words (each voice keeps those its own g2p turns into the
# phrase) and other words for "hey <word>"
ACCENT_OUT = os.path.join(OUT, "piper3")
W1 = ["hej", "hey", "hei", "héj", "ej", "ei", "jei", "jey", "хей", "хэй", "хеј", "эй", "ей", "гей", "χέι", "ჰეი"]
W2 = ["grok", "grók", "groc", "грок", "ґрок", "γκροκ", "გროკ", "grock"]
OTHER = ["brat", "drug", "klub", "grip", "glas", "krut", "trak", "front", "брат", "друг", "клуб", "крут", "глас"]


def run_accent_voice(args):
    model, n_pos = args
    import soundfile as sf

    name = f"{model}.train3.000"
    os.makedirs(ACCENT_OUT, exist_ok=True)
    jpath = os.path.join(ACCENT_OUT, name + ".jsonl")
    if os.path.exists(jpath):
        return model, 0, 0, "exists"
    eng = PiperEngine(model)
    if not eng.phonemic:
        return model, 0, 0, "not phoneme based"
    rng = random.Random(seed_of("accent", model))

    def g2p(w):
        try:
            p = eng.g2p(w).strip().rstrip(".")
        except Exception:
            return None
        return p if p and all(c in eng.map for c in p) else None

    p1 = {g2p(w) for w in W1} - {None}
    p2 = {g2p(w) for w in W2} - {None}
    # A Latin spelling can make a Cyrillic or Greek voice's g2p fall back to English phonemes
    # (ɹ, ɒ, ɑ, eɪ), which the voice was never trained on: such readings are not used.
    pairs = sorted((a, b) for a in p1 for b in p2 if P.classify(a + " " + b) == "pos" and P.native(a + b))
    if not pairs:
        return model, 0, 0, f"no spelling gives the phrase (first words {sorted(p1)}, second {sorted(p2)})"
    others = sorted(o for o in ({g2p(w) for w in OTHER} - {None}) if all(P.tier(a + " " + o) == "far" for a, _ in pairs))
    n_spk = eng.v.config.num_speakers
    speakers = list(range(n_spk)) if n_spk and n_spk > 1 else [None]
    items = []
    for spk in speakers:
        for _ in range(max(40, n_pos // len(speakers))):
            a, b = rng.choice(pairs)
            sep, end = P._pick(rng, P.SEPS), P._pick(rng, P.ENDS)
            items.append((spk, dict(cat="pos", key="pause" if sep != " " else "plain", ph=a + sep + b + end)))
        for _ in range(max(30, int(0.7 * n_pos) // len(speakers))):
            a, b = rng.choice(pairs)
            r = rng.random()
            if r < 0.4:
                items.append((spk, dict(cat="conf", key="t:grok", ph=b + P._pick(rng, P.ENDS))))
            elif r < 0.6 or not others:
                items.append((spk, dict(cat="conf", key="t:hey", ph=a + P._pick(rng, P.ENDS))))
            else:
                items.append((spk, dict(cat="conf", key="t:hey other", ph=a + P._pick(rng, P.SEPS) + rng.choice(others) + P._pick(rng, P.ENDS))))
    rows, pos = [], 0
    gap = np.zeros(int(0.05 * SR), dtype=np.int16)
    with sf.SoundFile(os.path.join(ACCENT_OUT, name + ".flac.part"), "w", SR, 1, format="FLAC", subtype="PCM_16") as f:
        for spk, it in items:
            it["length_scale"] = round(float(np.exp(rng.uniform(np.log(0.85), np.log(1.75)))), 3)
            it["noise_scale"] = round(rng.uniform(0.35, 0.9), 3)
            it["noise_w"] = round(rng.uniform(0.5, 1.0), 3)
            try:
                res = eng.synth(it, spk)
            except Exception:
                res = None
            if res is None:
                continue
            audio, ph, t0, t1 = res
            if t0 is None:
                continue
            a0, a1 = trim_bounds(audio)
            a0 = min(a0, int(t0 * SR))
            a1 = max(a1, min(len(audio), int(t1 * SR) + 160))
            clip = audio[a0:a1]
            peak = float(np.abs(clip).max()) if len(clip) else 0.0
            dur = len(clip) / SR
            if peak < 1e-3 or dur < 0.15 or dur > 4:
                continue  # also drops the voices that turn a short phoneme string into babble
            if it["cat"] == "pos" and not (0.3 <= t1 - t0 <= 1.5):
                continue
            pcm = np.clip(clip / peak * 0.6 * 32767.0, -32768, 32767).astype(np.int16)
            f.write(pcm)
            f.write(gap)
            rows.append(dict(id=f"{name}/{len(rows)}", engine="piper", model=model, speaker=spk, split="train3", cat=it["cat"], key=it["key"],
                             accent="foreign-" + model[:2], ph=ph, text=None, lead=None, cont=None, length_scale=it["length_scale"],
                             noise_scale=it["noise_scale"], noise_w=it["noise_w"], shard=f"piper3/{name}.flac", offset=pos, n=len(pcm),
                             t0=round(t0 - a0 / SR, 4), t1=round(t1 - a0 / SR, 4)))
            pos += len(pcm) + len(gap)
    os.rename(os.path.join(ACCENT_OUT, name + ".flac.part"), os.path.join(ACCENT_OUT, name + ".flac"))
    with open(jpath, "w") as jf:
        for r in rows:
            jf.write(json.dumps(r, ensure_ascii=False) + "\n")
    return model, sum(r["cat"] == "pos" for r in rows), sum(r["cat"] == "conf" for r in rows), f"spellings {pairs[:3]}{'...' if len(pairs) > 3 else ''}; others {len(others)}"


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--engine", default="all")
    ap.add_argument("--split", default="all")
    ap.add_argument("--workers", type=int, default=6)
    ap.add_argument("--only", default="")
    ap.add_argument("--scale", type=float, default=1.0)
    ap.add_argument("--speakers-per-chunk", type=int, default=40)
    ap.add_argument("--accent", action="store_true", help="the accent voices (training only)")
    ap.add_argument("--pos", type=int, default=110, help="--accent: positives per voice")
    a = ap.parse_args()
    if a.accent:
        t0 = time.time()
        with mp.Pool(a.workers, maxtasksperchild=1) as pool:
            for model, n_pos, n_conf, note in pool.imap_unordered(run_accent_voice, [(m, a.pos) for m in V.PIPER_ACCENT if a.only in m]):
                print(f"{time.time() - t0:5.0f}s {model}: {n_pos} positives, {n_conf} confusables; {note}", flush=True)
        return
    jobs = []
    for engine, model, split, speakers, plan_key in units():
        if a.engine not in ("all", engine) or a.split not in ("all", split) or a.only not in model:
            continue
        n = a.speakers_per_chunk
        for c, i in enumerate(range(0, len(speakers), n)):
            jobs.append((engine, model, split, speakers[i : i + n], plan_key, c, a.scale))
    print(len(jobs), "units", flush=True)
    t0 = time.time()
    total = 0
    with mp.Pool(a.workers, maxtasksperchild=1) as pool:
        for name, n, dt in pool.imap_unordered(run_unit, jobs):
            total += n
            print(f"{time.time() - t0:7.0f}s {name}: {n} clips in {dt:.0f}s (total {total})", flush=True)


if __name__ == "__main__":
    main()
