#!/usr/bin/env python3
"""Install the trained models in the crate and write the parity vectors.

  crates/wakeword/models/hey_grok_{s,m,l,exact,verify}.wwm   the containers (presets in the header)
  crates/wakeword/tests/vectors/frontend.bin       features and levels of the clips in e2e.bin, from the NumPy reference
  crates/wakeword/tests/vectors/net_{s,m,l,x}.bin  features -> logits, from the NumPy integer reference
  crates/wakeword/tests/vectors/e2e.bin            PCM -> per-frame detector score (gate off), reference
  crates/wakeword/tests/vectors/verify.bin         verifier windows -> scores, reference

Every expected value is computed by ref.py (NumPy), never by the Rust code, and the script
refuses to write vectors if the Rust code (through the FFI) disagrees with them.

usage: install.py --s models/s_r3.wwm --m models/m_r3.wwm --l models/l_r3.wwm --exact models/x_r3.wwm
                  --verify models/verify_v2_a.wwm [--default m]
"""
import argparse
import os
import re
import struct
import sys

import numpy as np

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import device  # noqa: E402
import model as Mod  # noqa: E402
import ref  # noqa: E402
import windows as W  # noqa: E402
from common import CRATE, DATA, smooth_scores  # noqa: E402


def u32(v):
    return struct.pack("<I", int(v))


def ref_scores(blob, pcm):
    """The detector's per-frame score with the gate off, from the reference implementation."""
    m = Mod.parse(blob)
    feats = ref.features(pcm)
    s = smooth_scores(ref.net_run(m, feats), m["smooth"])
    out = np.zeros(len(feats), dtype=np.uint8)
    out[1::2] = s[: len(out[1::2])]
    out[2::2] = s[: len(out[2::2])]  # the score holds until the next network step
    return out


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    for s in "sml":
        ap.add_argument("--" + s, required=True)
    ap.add_argument("--default", default="m")
    ap.add_argument("--verify", default="", help="second-stage verifier container to install as hey_grok_verify.wwm")
    ap.add_argument("--exact", default="", help="the 'exact' model (m topology) to install as hey_grok_exact.wwm")
    a = ap.parse_args()
    blobs = {s: open(getattr(a, s), "rb").read() for s in "sml"}
    default_key = a.default
    os.makedirs(os.path.join(CRATE, "models"), exist_ok=True)
    vec = os.path.join(CRATE, "tests", "vectors")
    os.makedirs(vec, exist_ok=True)
    for s, b in blobs.items():
        open(os.path.join(CRATE, "models", f"hey_grok_{s}.wwm"), "wb").write(b)
    if a.exact:
        blobs["x"] = open(a.exact, "rb").read()
        open(os.path.join(CRATE, "models", "hey_grok_exact.wwm"), "wb").write(blobs["x"])

    # clips: rendered test-voice scenes plus synthetic extremes
    rows = W.load_rows("test")
    scene = W.Scene("test")
    rng = np.random.default_rng(5)
    pos = [r for r in rows if r["cat"] == "pos" and r.get("t1") and not r.get("cont") and not r.get("lead") and r["accent"] == "en"]
    conf = [r for r in rows if r["cat"] == "conf" and r["key"] in ("t:hey greg", "sub:K>t")]
    default_blob = blobs[default_key]
    M = device.Model(default_blob)
    vblob = open(a.verify, "rb").read() if a.verify else None
    V = device.Verifier(vblob) if vblob else None
    clips = []
    thr = default_blob[13]
    # a positive that the default model detects clearly, in mild noise, with a quiet lead-in
    for r in pos[::37]:
        pcm, t_end, info = scene.render(r, rng, snr_db=20.0, ctx=0.9, u_hi=1.2, extras=False, speed=False, noise_kind="env", level_db=-24.0)
        dets, tr = M.detect(pcm, gate=True)
        dets2, _ = M.detect(pcm, gate=False)
        if len(dets) == 1 and len(dets2) == 1 and tr["score"].max() >= min(253, thr + 10):
            clips.append(("pos_" + r["model"], pcm[: int(2.6 * 16000)]))
            break
    assert clips, "no clearly detected positive found for the vectors"
    pcm, _, _ = scene.render(conf[0], rng, snr_db=15.0, ctx=0.5, u_hi=1.2, extras=False, speed=False, level_db=-20.0)
    clips.append(("conf_" + conf[0]["key"][2:].replace(" ", "_"), pcm[: 2 * 16000]))
    noise, _ = scene.bank.sample(rng, 2 * 16000, "music")
    clips.append(("music", np.clip(noise * 20000, -32768, 32767).astype(np.int16)))
    syn = np.concatenate([
        np.zeros(3200), rng.integers(-32768, 32767, 6400), np.full(3200, 32767), np.full(3200, -32768),
        (np.sin(np.arange(9600) * 0.3) * 30000), rng.normal(0, 3, 6400) + 1500,
    ]).astype(np.int16)
    clips.append(("synthetic", syn))

    with open(os.path.join(vec, "frontend.bin"), "wb") as f:
        f.write(u32(len(clips)))
        for name, pcm in clips:
            feats, lev = ref.features(pcm, True)
            rf, rl = device.features(pcm, True)
            assert np.array_equal(feats, rf) and np.array_equal(lev, rl), f"front-end parity broken on {name}"
            # the audio itself is in e2e.bin (same clips, same order)
            f.write(u32(len(feats)) + feats.tobytes() + lev.astype("<i4").tobytes())
    feats = np.concatenate([ref.features(pcm) for _, pcm in clips])[:460]
    for s, b in blobs.items():
        lg = ref.net_run(Mod.parse(b), feats)
        assert np.array_equal(lg, device.Model(b).run(feats)), f"network parity broken for {s}"
        with open(os.path.join(vec, f"net_{s}.bin"), "wb") as f:
            f.write(u32(len(feats)) + feats.tobytes() + u32(len(lg)) + lg.tobytes())
    with open(os.path.join(vec, "e2e.bin"), "wb") as f:
        f.write(u32(len(clips)))
        for name, pcm in clips:
            sc = ref_scores(default_blob, pcm)
            _, tr = M.detect(pcm, gate=False)
            assert np.array_equal(sc, tr["score"]), f"detector score parity broken on {name}"
            nb = name.encode()
            f.write(u32(len(nb)) + nb + u32(len(pcm)) + pcm.astype("<i2").tobytes() + u32(len(sc)) + sc.tobytes())
    if V is not None:
        # second stage: candidate windows -> score, expected values from the NumPy reference
        open(os.path.join(CRATE, "models", "hey_grok_verify.wwm"), "wb").write(vblob)
        va = np.load(os.path.join(DATA, "feat2", "verif_val.npz"))
        pick = np.concatenate([np.nonzero(va["grp"] == g)[0][:: max(1, (va["grp"] == g).sum() // 6)][:6] for g in (0, 1, 2)])
        wins = va["X"][pick]
        vm = Mod.parse(vblob)
        exp = np.array([ref.sigmoid_u8(ref.net_run(vm, w)[-1:])[0] for w in wins], dtype=np.uint8)
        assert np.array_equal(exp, V.score(wins)), "verifier parity broken"
        with open(os.path.join(vec, "verify.bin"), "wb") as f:
            f.write(u32(len(wins)) + wins.tobytes() + exp.tobytes())
        print("verifier:", len(vblob), "bytes; stage-1 threshold", vblob[25], "thresholds", list(vblob[12:15]), "vector scores", exp.tolist())
    src = os.path.join(CRATE, "src", "models.rs")
    txt = open(src).read()
    txt = re.sub(r"pub static DEFAULT: &\[u8\] = HEY_GROK_[SML];", f"pub static DEFAULT: &[u8] = HEY_GROK_{a.default.upper()};", txt)
    open(src, "w").write(txt)
    tot = sum(os.path.getsize(os.path.join(vec, n)) for n in os.listdir(vec))
    print("models:", {s: len(b) for s, b in blobs.items()}, "default:", a.default, "| vectors:", tot, "bytes;", [n for n, _ in clips])


if __name__ == "__main__":
    main()
