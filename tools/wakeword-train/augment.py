"""Channel simulation and mixing: room responses, background noise, microphone colouring, gain,
clipping, DC offset, rumble, speed drift. Everything is driven by a numpy Generator, so a seed
reproduces a sample exactly.
"""
import glob
import os

import numpy as np
import soundfile as sf
from scipy import signal

import common as C
from common import DATA, RAW, SR


# ----------------------------------------------------------------------------------------------
# Room impulse responses
# ----------------------------------------------------------------------------------------------
def _norm_rir(h):
    h = h.astype(np.float32)
    p = int(np.argmax(np.abs(h)))
    h = h[max(0, p - 16) :]  # drop the propagation delay: labels keep their timing
    h = h[: int(0.9 * SR)]
    return h / (np.sqrt(np.sum(h**2)) + 1e-9)


def mit_rirs(split):
    """Measured rooms (MIT IR survey, 270 responses). Every fifth one is held out for testing."""
    files = sorted(glob.glob(os.path.join(RAW, "mit_rir", "**", "*.wav"), recursive=True))
    out = []
    for i, f in enumerate(files):
        if (i % 5 == 0) != (split == "test"):
            continue
        x, sr = sf.read(f, dtype="float32")
        out.append(dict(h=_norm_rir(C.to_mono16k(x, sr)), kind="mit", dist=None))
    return out


def simulated_rirs(split, n=None):
    """Shoebox rooms with a controlled source distance (pyroomacoustics image method), cached."""
    n = n or (400 if split == "train" else 240)
    path = os.path.join(DATA, f"rir_sim_{split}.npz")
    if not os.path.exists(path):
        import pyroomacoustics as pra

        rng = np.random.default_rng(1234 if split == "train" else 4321)
        hs, dists, rt60s = [], [], []
        grid = [0.3, 1.0, 2.0, 4.0]
        while len(hs) < n:
            dims = np.array([rng.uniform(2.5, 8.0), rng.uniform(2.5, 6.0), rng.uniform(2.3, 3.2)])
            rt60 = rng.uniform(0.2, 0.8)
            dist = grid[len(hs) % 4] if split == "test" else float(np.exp(rng.uniform(np.log(0.3), np.log(4.0))))
            mic = np.array([rng.uniform(0.3, dims[0] - 0.3), rng.uniform(0.3, dims[1] - 0.3), rng.uniform(0.5, 1.5)])
            ang = rng.uniform(0, 2 * np.pi)
            src = mic + dist * np.array([np.cos(ang), np.sin(ang), rng.uniform(-0.2, 0.3)])
            if np.any(src < 0.2) or np.any(src > dims - 0.2):
                continue
            try:
                e_abs, max_order = pra.inverse_sabine(rt60, dims)
            except ValueError:
                continue
            room = pra.ShoeBox(dims, fs=SR, materials=pra.Material(e_abs), max_order=min(max_order, 25))
            room.add_source(src)
            room.add_microphone(mic)
            room.compute_rir()
            hs.append(_norm_rir(np.asarray(room.rir[0][0])))
            dists.append(dist)
            rt60s.append(rt60)
        m = max(len(h) for h in hs)
        arr = np.zeros((len(hs), m), dtype=np.float32)
        for i, h in enumerate(hs):
            arr[i, : len(h)] = h
        np.savez_compressed(path, h=arr, dist=np.array(dists), rt60=np.array(rt60s))
    z = np.load(path)
    return [dict(h=np.trim_zeros(h, "b"), kind="sim", dist=float(d)) for h, d in zip(z["h"], z["dist"])]


def apply_rir(x, h):
    y = signal.fftconvolve(x, h, mode="full")[: len(x)]
    return y.astype(np.float32)


# ----------------------------------------------------------------------------------------------
# Microphone / channel colouring
# ----------------------------------------------------------------------------------------------
def mic_filter(rng, kind=None):
    """Second-order sections of a random microphone-like response.

    'mems'   high-pass at 40..180 Hz plus a resonance bump at 4..7.5 kHz (what a small MEMS port does)
    'cheap'  band-limited 150..400 Hz to 3..5 kHz with ripple (electret capsule behind a small hole)
    'tilt'   a random spectral tilt (first-order shelf)
    """
    kind = kind or rng.choice(["mems", "cheap", "tilt"], p=[0.5, 0.25, 0.25])
    sos = []
    if kind == "mems":
        sos.append(signal.butter(rng.integers(1, 3), rng.uniform(40, 180), "highpass", fs=SR, output="sos"))
        f0, q, g = rng.uniform(4000, 7500), rng.uniform(1.0, 4.0), rng.uniform(2.0, 10.0)
        sos.append(_peaking(f0, q, g))
    elif kind == "cheap":
        sos.append(signal.butter(2, [rng.uniform(150, 400), rng.uniform(3000, 5000)], "bandpass", fs=SR, output="sos"))
        sos.append(_peaking(rng.uniform(800, 2500), rng.uniform(1.0, 3.0), rng.uniform(-6.0, 6.0)))
    else:
        sos.append(_shelf(rng.uniform(300, 3000), rng.uniform(-10.0, 10.0)))
    return np.vstack(sos)


def _peaking(f0, q, gain_db):
    a = 10 ** (gain_db / 40)
    w0 = 2 * np.pi * f0 / SR
    al = np.sin(w0) / (2 * q)
    b = [1 + al * a, -2 * np.cos(w0), 1 - al * a]
    den = [1 + al / a, -2 * np.cos(w0), 1 - al / a]
    return np.array([[b[0] / den[0], b[1] / den[0], b[2] / den[0], 1.0, den[1] / den[0], den[2] / den[0]]])


def _shelf(f0, gain_db):
    a = 10 ** (gain_db / 40)
    w0 = 2 * np.pi * f0 / SR
    al = np.sin(w0) / 2 * np.sqrt(2)
    c = np.cos(w0)
    b0 = a * ((a + 1) + (a - 1) * c + 2 * np.sqrt(a) * al)
    b1 = -2 * a * ((a - 1) + (a + 1) * c)
    b2 = a * ((a + 1) + (a - 1) * c - 2 * np.sqrt(a) * al)
    a0 = (a + 1) - (a - 1) * c + 2 * np.sqrt(a) * al
    a1 = 2 * ((a - 1) - (a + 1) * c)
    a2 = (a + 1) - (a - 1) * c - 2 * np.sqrt(a) * al
    return np.array([[b0 / a0, b1 / a0, b2 / a0, 1.0, a1 / a0, a2 / a0]])


def speed(x, factor):
    """Resample so that the clip plays `factor` times faster (pitch and tempo together)."""
    if abs(factor - 1.0) < 1e-3:
        return x
    n = int(round(len(x) / factor))
    pos = np.arange(n) * factor
    i = np.minimum(pos.astype(np.int64), len(x) - 2)
    fr = (pos - i).astype(np.float32)
    return (x[i] * (1 - fr) + x[i + 1] * fr).astype(np.float32)


def rms(x):
    return float(np.sqrt(np.mean(np.square(x, dtype=np.float64)) + 1e-12))


def active_rms(x):
    """RMS over the 20 ms blocks within 30 dB of the loudest one (speech level without pauses)."""
    n = len(x) // 320
    if n < 2:
        return rms(x)
    e = np.mean(np.square(x[: n * 320].reshape(n, 320), dtype=np.float64), axis=1)
    keep = e > e.max() * 1e-3
    return float(np.sqrt(e[keep].mean() + 1e-12))


# ----------------------------------------------------------------------------------------------
# Noise
# ----------------------------------------------------------------------------------------------
def synth_noise(rng, n, kind=None):
    kind = kind or rng.choice(["white", "pink", "brown", "hum", "clicks"])
    if kind == "white":
        return rng.standard_normal(n).astype(np.float32)
    if kind in ("pink", "brown"):
        spec = np.fft.rfft(rng.standard_normal(n))
        f = np.maximum(np.arange(len(spec)), 1.0)
        spec /= f ** (0.5 if kind == "pink" else 1.0)
        y = np.fft.irfft(spec, n)
        return (y / (np.std(y) + 1e-9)).astype(np.float32)
    if kind == "hum":
        f0 = rng.choice([50.0, 60.0, 100.0, 120.0])
        t = np.arange(n) / SR
        y = sum(rng.uniform(0.1, 1.0) * np.sin(2 * np.pi * f0 * h * t + rng.uniform(0, 6.28)) for h in range(1, 8))
        return (y + 0.05 * rng.standard_normal(n)).astype(np.float32)
    y = 0.01 * rng.standard_normal(n)
    for _ in range(rng.integers(1, 8)):
        p = rng.integers(0, n)
        ln = rng.integers(8, 400)
        seg = rng.standard_normal(ln) * np.exp(-np.arange(ln) / (ln / 5))
        y[p : p + ln] += (rng.uniform(3, 30) * seg)[: n - p]
    return y.astype(np.float32)


class NoiseBank:
    """Background material of one split ('train' or 'test'): stationary environments, sound
    events, music, babble/speech, synthetic noise. Train and test use disjoint recordings."""

    KINDS = ["env", "event", "music", "speech", "musan", "synth"]

    def __init__(self, split):
        self.split = split
        self.packs = {}
        for kind, names in dict(env=["demand"], event=["esc50"], music=["gtzan"], speech=["ami"], musan=["musan_noise"]).items():
            ps = [C.Pack(f"{n}_{split}") for n in names if C.pack_exists(f"{n}_{split}")]
            if ps:
                self.packs[kind] = ps
        self.speech_files = None

    def kinds(self):
        return [k for k in self.KINDS if k == "synth" or k in self.packs]

    def sample(self, rng, n, kind=None):
        """-> (float32 noise of n samples, kind)"""
        if kind is None:
            ks = self.kinds()
            w = np.array([dict(env=3, event=1.5, music=2, speech=1.5, musan=2, synth=1)[k] for k in ks], dtype=float)
            kind = ks[rng.choice(len(ks), p=w / w.sum())]
        if kind == "synth":
            return synth_noise(rng, n), kind
        p = self.packs[kind][rng.integers(len(self.packs[kind]))]
        if kind in ("event", "musan"):
            # short clips: string a few together with gaps
            out = np.zeros(n, dtype=np.float32)
            pos = int(rng.integers(0, max(1, n // 4)))
            while pos < n:
                r = p.rows[rng.integers(len(p.rows))]
                take = min(r["n"], n - pos, 6 * SR)
                off = r["offset"] + int(rng.integers(0, r["n"] - take + 1))
                out[pos : pos + take] = p.read_range(off, take).astype(np.float32) / 32768.0
                pos += take + int(rng.integers(0, SR)) if kind == "event" else take
            return out, kind
        r = p.rows[rng.integers(len(p.rows))]
        if r["n"] <= n:
            x = p.read(rng.integers(len(p.rows))).astype(np.float32) / 32768.0
            return np.resize(x, n), kind
        off = r["offset"] + int(rng.integers(0, r["n"] - n))
        return p.read_range(off, n).astype(np.float32) / 32768.0, kind


def mix_at_snr(speech, noise, snr_db, ref_rms=None):
    """Scales the noise so that `ref_rms` (default: active level of `speech`) over the noise RMS is snr_db."""
    s = ref_rms if ref_rms is not None else active_rms(speech)
    nr = rms(noise)
    if nr < 1e-7:
        return speech
    return speech + noise * (s / nr / (10 ** (snr_db / 20)))


def finish(x, rng, level_db=None, ref_rms=None, allow_clip=True):
    """Final channel: microphone colouring, gain to a target level, self-noise, DC, rumble,
    clipping; -> int16. `ref_rms` is the level of the wanted speech inside x (so that the gain is
    set by the speech, not by the noise)."""
    if rng.random() < 0.6:
        x = signal.sosfilt(mic_filter(rng), x).astype(np.float32)
    ref = ref_rms if ref_rms is not None else active_rms(x)
    level_db = rng.uniform(-48.0, -14.0) if level_db is None else level_db
    g = 10 ** (level_db / 20) / max(ref, 1e-6)
    x = x * g
    if allow_clip and rng.random() < 0.05:
        x = x * 10 ** (rng.uniform(0, 12) / 20) / max(np.abs(x).max(), 1e-6)  # peak up to 12 dB over full scale
    r = rng.random()
    if r > 0.03:  # a real converter is never digitally silent
        x = x + 10 ** (rng.uniform(-80.0, -58.0) / 20) * rng.standard_normal(len(x)).astype(np.float32)
    if rng.random() < 0.3:
        x = x + rng.uniform(-0.06, 0.06)
    if rng.random() < 0.15:
        t = np.arange(len(x)) / SR
        x = x + 10 ** (rng.uniform(-40.0, -18.0) / 20) * np.sin(2 * np.pi * rng.uniform(8.0, 60.0) * t + rng.uniform(0, 6.28)).astype(np.float32)
    return np.clip(np.round(x * 32767.0), -32768, 32767).astype(np.int16)
