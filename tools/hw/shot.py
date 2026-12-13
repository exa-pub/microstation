#!/usr/bin/env python3
"""Decode dumps of the bring-up console from a serial log.

  shot.py LOG OUT.png          the last `shot` (lines `#S <hex>`: runs of count, RGB565 big-endian)
  shot.py --mic LOG OUT.wav    the last `mic`/`echo` dump (lines `#M <hex>`: i16 little-endian, 16 kHz)
  shot.py --rec LOG OUT.wav    the last `rec` dump (lines `#P <base64>`: the same samples)
"""
import base64, re, struct, sys, wave, zlib


def last_dump(log, tag, b64=False):
    data, cur, done = None, [], False
    for line in open(log, "rb").read().decode("latin1").splitlines():
        line = re.sub(r"\x1b\[[0-9;]*m", "", line).strip()
        if not line.startswith(tag + " "):
            continue
        body = line[len(tag) + 1:]
        if body.startswith("end"):
            data, cur = (base64.b64decode("".join(cur)) if b64 else bytes.fromhex("".join(cur))), []
            want = int(body.split()[1])
            if len(data) != want:
                print(f"warning: {len(data)} bytes decoded, {want} announced", file=sys.stderr)
        else:
            cur.append(body)
    if data is None:
        sys.exit(f"no complete {tag} dump in {log}")
    return data


def png(path, w, h, rgb):
    def chunk(kind, body):
        return struct.pack(">I", len(body)) + kind + body + struct.pack(">I", zlib.crc32(kind + body))
    raw = b"".join(b"\0" + rgb[y * w * 3:(y + 1) * w * 3] for y in range(h))
    open(path, "wb").write(b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", struct.pack(">IIBBBBB", w, h, 8, 2, 0, 0, 0))
                           + chunk(b"IDAT", zlib.compress(raw, 9)) + chunk(b"IEND", b""))


if sys.argv[1] in ("--mic", "--rec"):
    pcm = last_dump(sys.argv[2], "#M") if sys.argv[1] == "--mic" else last_dump(sys.argv[2], "#P", True)
    with wave.open(sys.argv[3], "wb") as f:
        f.setnchannels(1); f.setsampwidth(2); f.setframerate(16000); f.writeframes(pcm)
    print(f"{len(pcm) // 2} samples -> {sys.argv[3]}")
else:
    runs = last_dump(sys.argv[1], "#S")
    out = bytearray()
    for i in range(0, len(runs), 3):
        n, p = runs[i], runs[i + 1] << 8 | runs[i + 2]
        r, g, b = p >> 11, (p >> 5) & 63, p & 31
        out += bytes(((r << 3) | (r >> 2), (g << 2) | (g >> 4), (b << 3) | (b >> 2))) * n
    w, h = 320, 240
    if len(out) != w * h * 3:
        print(f"warning: {len(out) // 3} pixels, expected {w * h}", file=sys.stderr)
        out = (out + bytes(w * h * 3))[:w * h * 3]
    png(sys.argv[2], w, h, bytes(out))
    print(f"{len(runs)} bytes of runs -> {sys.argv[2]}")
