"""The network in PyTorch (float training with batch norm, folding, quantisation-aware
fine-tuning) and its integer container `WWM1`, the file crates/wakeword runs.

Activations are ReLU6 with the fixed scale 6/255 (u8), inputs are the int8 features / 32, weights
get one symmetric int8 scale per output channel. Layout and arithmetic: crates/wakeword/src/net.rs.
"""
import struct
import sys

import numpy as np
import torch
import torch.nn as nn
import torch.nn.functional as F

S_IN = 1.0 / 32.0
S_ACT = 6.0 / 255.0

SIZES = {
    # name: (channels, dilations of the depthwise-separable blocks, depthwise taps, head steps[, stride])
    "s": (32, (1, 2, 4), 5, 8),
    "m": (48, (1, 2, 4, 2), 5, 8),
    "l": (64, (1, 2, 4, 2), 5, 8),
    # the second-stage verifier: run once over a 96-frame window
    "v2": (96, (1, 2, 4, 8, 1, 2), 5, 16, 2),
}


def _round_ste(x):
    return x + (torch.round(x) - x).detach()


def fq_act(x):
    """ReLU6 followed by the u8 grid."""
    return _round_ste(torch.clamp(x, 0.0, 6.0) / S_ACT) * S_ACT


def fq_weight(w):
    """Symmetric int8 per output channel (dim 0)."""
    s = w.detach().abs().flatten(1).amax(dim=1).clamp_min(1e-8) / 127.0
    s = s.view(-1, *([1] * (w.dim() - 1)))
    return _round_ste(w / s).clamp(-127, 127) * s


def _spec(size):
    """-> (first-layer channels, [(depthwise taps, dilation, output channels)], head steps, stride)."""
    sp = SIZES[size]
    c, dils, k, head_t = sp[:4]
    return c, [(k, d, c) for d in dils], head_t, (sp[4] if len(sp) > 4 else 2)


class Net(nn.Module):
    def __init__(self, size="m"):
        super().__init__()
        c1, blocks, head_t, stride = _spec(size)
        self.stride = stride
        self.size, self.c, self.blocks, self.head_t = size, c1, blocks, head_t
        self.dils, self.k = tuple(b[1] for b in blocks), blocks[0][0]
        self.conv1 = nn.Conv1d(32, c1, 5, stride=self.stride, bias=False)
        self.bn1 = nn.BatchNorm1d(c1)
        cins = [c1] + [b[2] for b in blocks[:-1]]
        self.dw = nn.ModuleList([nn.Conv1d(ci, ci, k, dilation=d, groups=ci, bias=False) for ci, (k, d, _co) in zip(cins, blocks)])
        self.dwbn = nn.ModuleList([nn.BatchNorm1d(ci) for ci in cins])
        self.pw = nn.ModuleList([nn.Conv1d(ci, co, 1, bias=False) for ci, (_k, _d, co) in zip(cins, blocks)])
        self.pwbn = nn.ModuleList([nn.BatchNorm1d(co) for (_k, _d, co) in blocks])
        self.head = nn.Conv1d(blocks[-1][2], 1, head_t)
        self.folded = False  # after fold(): convs carry a bias, BN is gone, forward is quantisation-aware
        nn.init.constant_(self.head.bias, -4.0)

    def _conv(self, conv, bn, x, act=True):
        if self.folded:
            x = F.conv1d(x, fq_weight(conv.weight), conv.bias, conv.stride, 0, conv.dilation, conv.groups)
            return fq_act(x) if act else x
        x = bn(conv(x))
        return torch.clamp(x, 0.0, 6.0) if act else x

    def forward(self, feats):
        """feats: [B, T, 32] int8-valued tensor -> logits [B, T // 2]."""
        x = feats.float().transpose(1, 2) * S_IN
        x = self._conv(self.conv1, self.bn1, F.pad(x, (5 - self.stride, 0)))
        for (k, d, _co), dw, dwbn, pw, pwbn in zip(self.blocks, self.dw, self.dwbn, self.pw, self.pwbn):
            x = self._conv(dw, dwbn, F.pad(x, ((k - 1) * d, 0)))
            x = self._conv(pw, pwbn, x)
        x = F.pad(x, (self.head_t - 1, 0))
        if self.folded:
            w = self.head.weight
            s = w.detach().abs().max().clamp_min(1e-8) / 127.0
            x = F.conv1d(x, _round_ste(w / s).clamp(-127, 127) * s, self.head.bias)
        else:
            x = self.head(x)
        return x.squeeze(1)

    def fold(self):
        """Folds batch norm into the convolutions and switches to quantisation-aware forward."""
        assert not self.folded
        pairs = [(self.conv1, self.bn1)] + [p for z in zip(zip(self.dw, self.dwbn), zip(self.pw, self.pwbn)) for p in z]
        for conv, bn in pairs:
            g = bn.weight.data / torch.sqrt(bn.running_var + bn.eps)
            conv.weight.data = conv.weight.data * g.view(-1, 1, 1)
            conv.bias = nn.Parameter(bn.bias.data - bn.running_mean * g)
        self.bn1 = nn.Identity()
        self.dwbn = nn.ModuleList([nn.Identity() for _ in self.dils])
        self.pwbn = nn.ModuleList([nn.Identity() for _ in self.dils])
        self.folded = True
        return self

    def export(self, thresholds=(128, 160, 200), smooth=2, calib=(0.0, 1.0)):
        """-> dict for pack(): the integer parameters.

        calib = (shift, tau): the exported logit is (logit - shift) / tau. An affine change of the
        output scale, folded into the head's bias and multiplier (no change to the device code).
        Round 3 uses it to put the operating points in the middle of the 8-bit score range: a
        well-separated model otherwise needs thresholds of 250..254, where one step of the score
        is a factor of two in false accepts."""
        assert self.folded
        c_shift, c_tau = calib

        def conv(c, s_in):
            w = c.weight.detach().double().numpy()
            b = c.bias.detach().double().numpy()
            s = np.maximum(np.abs(w).reshape(w.shape[0], -1).max(axis=1), 1e-8) / 127.0
            wq = np.clip(np.round(w / s.reshape(-1, 1, 1)), -127, 127).astype(np.int8)
            bq = np.round(b / (s_in * s)).astype(np.int64)
            mult = np.round(s_in * s / S_ACT * (1 << 24)).astype(np.int64)
            assert np.abs(bq).max() < 2**31 and mult.max() < 2**31
            return wq, bq, mult

        m = dict(conv1_k=5, stride=self.stride, c0=self.c, head_t=self.head_t, thresholds=tuple(thresholds), smooth=smooth)
        w, b, mu = conv(self.conv1, S_IN)
        m["conv1_w"], m["conv1_b"], m["conv1_m"] = w.transpose(0, 2, 1), b, mu  # [c, k, 32]: frame-major
        m["blocks"] = []
        for (k, d, _co), dw, pw in zip(self.blocks, self.dw, self.pw):
            dww, dwb, dwm = conv(dw, S_ACT)
            pww, pwb, pwm = conv(pw, S_ACT)
            m["blocks"].append(dict(k=k, dil=d, dw_w=dww[:, 0, :].T.copy(), dw_b=dwb, dw_m=dwm, pw_w=pww[:, :, 0], pw_b=pwb, pw_m=pwm))
        hw = self.head.weight.detach().double().numpy()[0]  # [c, t]
        s = max(np.abs(hw).max(), 1e-8) / 127.0
        m["head_w"] = np.clip(np.round(hw / s), -127, 127).astype(np.int8).T.copy()  # [t, c]
        m["head_bias"] = int(round((float(self.head.bias.detach()) - c_shift) / (S_ACT * s)))
        m["head_shift"] = 24
        m["head_mult"] = int(round(16.0 * S_ACT * s / c_tau * (1 << 24)))
        return m


def n_params(size):
    c1, blocks, head_t, _stride = _spec(size)
    n, ci = 32 * 5 * c1, c1
    for k, _d, co in blocks:
        n += k * ci + ci * co
        ci = co
    return n + head_t * ci


# ----------------------------------------------------------------------------------------------
# The WWM1 container: writer and parser (layout: crates/wakeword/src/net.rs)
# ----------------------------------------------------------------------------------------------
HEADER = 40


def pack(m):
    """m: dict with conv1_k, stride, c0, conv1_w [c0,k,32] i8, conv1_b/_m i32[c0], blocks
    [{k, dil, dw_w [k,c] i8, dw_b, dw_m, pw_w [cout,cin] i8, pw_b, pw_m}], head_t, head_w [t,c] i8,
    head_bias, head_mult, head_shift, thresholds (3), smooth."""
    body = bytearray()
    for b in m["blocks"]:
        c_out, c_in = b["pw_w"].shape
        body += struct.pack("<BBHHH", b["k"], b["dil"], c_in, c_out, 0)
    def conv(w, bias, mult):
        return np.asarray(w, dtype=np.int8).tobytes() + np.asarray(bias, dtype="<i4").tobytes() + np.asarray(mult, dtype="<i4").tobytes()
    body += conv(m["conv1_w"], m["conv1_b"], m["conv1_m"])
    for b in m["blocks"]:
        body += conv(b["dw_w"], b["dw_b"], b["dw_m"]) + conv(b["pw_w"], b["pw_b"], b["pw_m"])
    body += np.asarray(m["head_w"], dtype=np.int8).tobytes()
    s = 0
    for v in body:
        s = (s * 31 + v) & 0xFFFFFFFF
    thr = list(m.get("thresholds", (128, 160, 200)))
    hdr = b"WWM1" + struct.pack("<BBBBBBH", 1, 32, len(m["blocks"]), m["head_t"], m["conv1_k"], m["stride"], m["c0"])
    hdr += struct.pack("<BBBB", thr[0], thr[1], thr[2], m.get("smooth", 2))
    # byte 25: for a verifier, the stage-1 threshold it sits behind (0 otherwise)
    hdr += struct.pack("<iiBBH", int(m["head_bias"]), int(m["head_mult"]), int(m["head_shift"]), int(m.get("candidate", 0)), 0)
    hdr += struct.pack("<II", HEADER + len(body), s) + b"\0\0\0\0"
    assert len(hdr) == HEADER
    return bytes(hdr) + bytes(body)


def parse(blob):
    assert blob[:4] == b"WWM1" and blob[4] == 1
    n_mel, n_blocks, head_t, k1, stride, c0 = struct.unpack_from("<BBBBBH", blob, 5)
    m = dict(conv1_k=k1, stride=stride, c0=c0, head_t=head_t, thresholds=list(blob[12:15]), smooth=blob[15])
    m["head_bias"], m["head_mult"], m["head_shift"] = struct.unpack_from("<iiB", blob, 16)
    at = HEADER + 8 * n_blocks
    def take(n, dt, shape):
        nonlocal at
        a = np.frombuffer(blob, dtype=dt, count=n, offset=at).reshape(shape)
        at += a.nbytes
        return a
    m["conv1_w"] = take(c0 * k1 * 32, np.int8, (c0, k1, 32))
    m["conv1_b"] = take(c0, "<i4", (c0,))
    m["conv1_m"] = take(c0, "<i4", (c0,))
    m["blocks"] = []
    c = c0
    for i in range(n_blocks):
        k, dil, c_in, c_out, _ = struct.unpack_from("<BBHHH", blob, HEADER + 8 * i)
        b = dict(k=k, dil=dil)
        b["dw_w"] = take(k * c_in, np.int8, (k, c_in))
        b["dw_b"] = take(c_in, "<i4", (c_in,))
        b["dw_m"] = take(c_in, "<i4", (c_in,))
        b["pw_w"] = take(c_out * c_in, np.int8, (c_out, c_in))
        b["pw_b"] = take(c_out, "<i4", (c_out,))
        b["pw_m"] = take(c_out, "<i4", (c_out,))
        m["blocks"].append(b)
        c = c_out
    m["head_w"] = take(head_t * c, np.int8, (head_t, c))
    assert at == len(blob)
    return m


def export_checkpoint(ck):
    """A training checkpoint (train.py, finetune.py, verifier.py) -> container bytes, with the
    default presets in the header (thresholds.py and `verifier.py calibrate` set the real ones).
    Uses the quantisation-aware state; without one, folds the float state."""
    m = Net(ck["size"])
    if "qat" in ck:
        m.fold()
        m.load_state_dict(ck["qat"])
    else:
        m.load_state_dict(ck["float"])
        m.eval()
        m.fold()
    m.eval()
    if ck["size"].startswith("v"):
        return pack(dict(m.export(thresholds=(128, 160, 200), smooth=1), candidate=128))
    smooth = ck.get("args", {}).get("smooth", 2)
    return pack(m.export(smooth=smooth, calib=tuple(ck.get("calib", (0.0, 1.0)))))


if __name__ == "__main__":
    if len(sys.argv) != 3:
        sys.exit("usage: model.py checkpoint.pt out.wwm      (re-export a checkpoint)")
    torch.set_num_threads(2)
    blob = export_checkpoint(torch.load(sys.argv[1], weights_only=False))
    open(sys.argv[2], "wb").write(blob)
    print("wrote", sys.argv[2], len(blob), "bytes")
