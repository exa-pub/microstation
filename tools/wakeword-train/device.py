"""ctypes binding to the device code (crates/wakeword through ffi/, built on first use).

`features(pcm)` is what the firmware computes; `Model(blob).run(feats)` and `.detect(pcm)` are
the firmware's network and its complete streaming detector.
"""
import ctypes
import os
import subprocess

import numpy as np

from common import HERE, REPO

_LIB = None


class TraceRow(ctypes.Structure):
    _fields_ = [("level_q8", ctypes.c_int32), ("active_channels", ctypes.c_int32), ("raw", ctypes.c_int16), ("score", ctypes.c_uint8), ("gate_open", ctypes.c_uint8)]


TRACE_DTYPE = np.dtype([("level_q8", "<i4"), ("active_channels", "<i4"), ("raw", "<i2"), ("score", "u1"), ("gate_open", "u1")])


def lib(rebuild=False):
    global _LIB
    if _LIB is not None and not rebuild:
        return _LIB
    target = os.path.join(REPO, ".target", "wakeword-ffi")
    so = os.path.join(target, "release", "libwakeword_ffi.so")
    env = dict(os.environ, CARGO_TARGET_DIR=target, PATH=os.path.expanduser("~/.cargo/bin") + ":" + os.environ["PATH"])
    r = subprocess.run(["cargo", "build", "--release", "--quiet"], cwd=os.path.join(HERE, "ffi"), env=env, capture_output=True, text=True)
    if r.returncode != 0:
        raise RuntimeError("building wakeword-ffi failed:\n" + r.stderr)
    L = ctypes.CDLL(so)
    L.ww_features.restype = ctypes.c_size_t
    L.ww_features.argtypes = [ctypes.c_void_p, ctypes.c_size_t, ctypes.c_void_p, ctypes.c_void_p]
    L.ww_model_load.restype = ctypes.c_void_p
    L.ww_model_load.argtypes = [ctypes.c_char_p, ctypes.c_size_t]
    L.ww_model_run.restype = ctypes.c_size_t
    L.ww_model_run.argtypes = [ctypes.c_void_p, ctypes.c_void_p, ctypes.c_size_t, ctypes.c_void_p]
    L.ww_detect.restype = ctypes.c_size_t
    L.ww_detect.argtypes = [
        ctypes.c_void_p, ctypes.c_void_p, ctypes.c_size_t, ctypes.c_size_t, ctypes.c_uint8, ctypes.c_uint8, ctypes.c_int8, ctypes.c_uint8,
        ctypes.c_uint16, ctypes.c_uint16, ctypes.c_uint8, ctypes.c_void_p, ctypes.c_size_t, ctypes.c_void_p, ctypes.c_size_t, ctypes.c_void_p, ctypes.c_void_p,
    ]
    L.ww_verifier_load.restype = ctypes.c_void_p
    L.ww_verifier_load.argtypes = [ctypes.c_char_p, ctypes.c_size_t]
    L.ww_verifier_run.restype = None
    L.ww_verifier_run.argtypes = [ctypes.c_void_p, ctypes.c_void_p, ctypes.c_size_t, ctypes.c_size_t, ctypes.c_void_p]
    _LIB = L
    return L


def features(pcm, with_levels=False):
    """int16 mono 16 kHz -> int8 [frames, 32] (device features from the reset state)."""
    pcm = np.ascontiguousarray(pcm, dtype=np.int16)
    frames = len(pcm) // 320
    out = np.zeros((frames, 32), dtype=np.int8)
    lev = np.zeros(frames, dtype=np.int32)
    n = lib().ww_features(pcm.ctypes.data, len(pcm), out.ctypes.data, lev.ctypes.data)
    assert n == frames
    return (out, lev) if with_levels else out


class Model:
    def __init__(self, blob):
        self.blob = bytes(blob)
        self.h = lib().ww_model_load(self.blob, len(self.blob))
        if not self.h:
            raise ValueError("model rejected by the device code")
        self.stride = self.blob[9]

    def run(self, feats):
        """int8 [frames, 32] -> int8 logits (sixteenths), one per network step, from zero state."""
        feats = np.ascontiguousarray(feats, dtype=np.int8)
        out = np.zeros(len(feats) // self.stride + 1, dtype=np.int8)
        n = lib().ww_model_run(self.h, feats.ctypes.data, len(feats), out.ctypes.data)
        return out[:n]

    def detect(self, pcm, threshold=0, gate=True, gate_open_feat=16, gate_min_channels=3, gate_hang=50, refractory_ms=1500, chunk=320, batch=2):
        """The streaming detector over a buffer -> (detection positions in samples, per-frame trace)."""
        pcm = np.ascontiguousarray(pcm, dtype=np.int16)
        cap = len(pcm) // 320 + 2
        trace = np.zeros(cap, dtype=TRACE_DTYPE)
        dets = np.zeros(4096, dtype=np.uint64)
        frames = ctypes.c_size_t(0)
        opened = ctypes.c_size_t(0)
        nd = lib().ww_detect(
            self.h, pcm.ctypes.data, len(pcm), chunk, threshold, 1 if gate else 0, gate_open_feat, gate_min_channels, gate_hang, refractory_ms, batch,
            trace.ctypes.data, cap, dets.ctypes.data, len(dets), ctypes.byref(frames), ctypes.byref(opened),
        )
        return dets[: min(nd, len(dets))].astype(np.int64), trace[: frames.value]


class Verifier:
    """The second stage (crates/wakeword `Verifier`)."""

    def __init__(self, blob):
        self.blob = bytes(blob)
        self.h = lib().ww_verifier_load(self.blob, len(self.blob))
        if not self.h:
            raise ValueError("verifier rejected by the device code")
        self.t1 = self.blob[25]

    def score(self, windows):
        """int8 [count, frames <= 96, 32] -> u8 scores."""
        w = np.ascontiguousarray(windows, dtype=np.int8)
        out = np.zeros(len(w), dtype=np.uint8)
        lib().ww_verifier_run(self.h, w.ctypes.data, w.shape[1], len(w), out.ctypes.data)
        return out
