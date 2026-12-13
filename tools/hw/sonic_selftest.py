#!/usr/bin/env python3
"""Acoustic self-test of the sound modem on a Waveshare board with a bring-up image: the app's
sound session (`wifisonic`: the QR page and its redraws; `sonicrx`: a session the UI does not
show), the page's sound from the board's own speaker (`sonicself`) while the receiver listens.
Prints one line per trial (decoded or not, level, the microphone's `mic:` line: samples lost,
DMA restarts, the engine's longest gap). The board's daemon (`ws.py run $HW_DIR/w3.log`) must
run, and the WiFi list must be on the screen (`wifisonic` shows the page only from there).

  HW_DIR=... WS_MAC=... sonic_selftest.py VOLUME TRIALS [wifisonic|sonicrx] [PASSWORD]

Louder sources than the speaker: `micgain 30 18 LOUD_DB` (the receiver's digital gain), `dac N`.
(crates/sonic/README.md)"""
import os, re, sys, time, subprocess
HW = os.environ["HW_DIR"]; LOG = os.path.join(HW, "w3.log")
ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
def send(line):
    subprocess.run(["python3", ROOT + "/tools/hw/ws.py", "send", line], check=True)
def text():
    return re.sub(r"\x1b\[[0-9;]*m", "", open(LOG, "rb").read().decode("latin1").replace("\0", ""))
def wait(pat, start, timeout):
    t0 = time.time()
    while time.time() - t0 < timeout:
        m = re.search(pat, text()[start:])
        if m: return m
        time.sleep(0.2)
    return None
vol = int(sys.argv[1]); n = int(sys.argv[2])
cmd = sys.argv[3] if len(sys.argv) > 3 else "wifisonic"
pw = sys.argv[4] if len(sys.argv) > 4 else "dummy-pass-42"
ok = 0
for t in range(n):
    start = len(text())
    send(f"{cmd} TestNet")
    m = wait(r"sonic: session \S+ url (\S+)", start, 10)
    if not m: print("no session"); continue
    url = m.group(1)
    time.sleep(3.0)  # the page's full refresh
    s2 = len(text())
    send(f"sonicself {vol} {url} {pw}")
    wait(r"sonicself: \d+ samples played", s2, 30)
    time.sleep(1.5)
    tail = text()[s2:]
    got = "password received" in tail
    fails = re.findall(r"frame not accepted \(undecodable (\d+), not authentic (\d+)\), snr (-?\d+) dB, quality (\d+)", tail)
    mic = re.findall(r"mic: .*", tail)
    ok += got
    send("sonicstop") if not got else None
    time.sleep(1.0)
    tail = text()[s2:]
    mic = re.findall(r"mic: (.*)", tail)
    lv = [int(x) for x in re.findall(r"level (-?\d+) dBFS", tail)]
    clip = "clip true" in tail
    print(f"trial {t}: vol {vol} {'OK' if got else 'FAIL'} fails={fails} level max {max(lv) if lv else None} dBFS{' CLIP' if clip else ''} | {mic[-1] if mic else ''}", flush=True)
    time.sleep(4.0 if got else 1.0)
print(f"vol {vol}: {ok}/{n}")
