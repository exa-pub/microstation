#!/usr/bin/env python3
"""xfer.py LOG1 LOG2 N VOL [RATE] [--rec]: N acoustic password transfers, board 2's speaker -> board 1's microphone.
Board 1: `sonicrx` session (nothing is joined); board 2: `sonictx`. Prints one line per trial."""
import os, re, sys, time, subprocess
D = os.environ.get("HW_DIR", "/tmp/m5-hw")
LOG1, LOG2 = sys.argv[1], sys.argv[2]
n, vol = int(sys.argv[3]), int(sys.argv[4])
rate = int(sys.argv[5]) if len(sys.argv) > 5 and sys.argv[5].isdigit() else 16000
rec = "--rec" in sys.argv
PW = "test-Password-123"
def send(board, line):
    fd = os.open(os.path.join(D, "ser%d.fifo" % board), os.O_WRONLY | os.O_NONBLOCK)
    os.write(fd, line.encode() + b"\n"); os.close(fd)
def tail(path, pos):
    with open(path, "rb") as f:
        f.seek(pos); data = f.read()
    return re.sub(r"\x1b\[[0-9;]*m", "", data.decode("latin1")), pos + len(data)
def wait(path, pos, pattern, timeout):
    t0, buf = time.time(), ""
    while time.time() - t0 < timeout:
        text, pos = tail(path, pos); buf += text
        m = re.search(pattern, buf)
        if m: return m, buf, pos
        time.sleep(0.05)
    return None, buf, pos
ok = 0
for i in range(n):
    pos1 = os.path.getsize(LOG1); pos2 = os.path.getsize(LOG2)
    send(1, "sonicrx bringup")
    m, buf, p = wait(LOG1, pos1, r"sonic: session \d+ url (\S+)", 5)
    if not m: print("no session url"); send(1, "sonicstop"); time.sleep(1); continue
    url = m.group(1)
    time.sleep(0.8)
    if rec: send(1, "rec 9")
    time.sleep(0.2)
    send(2, f"sonictx {vol} {rate} {url} {PW}")
    m, buf, p = wait(LOG1, pos1, r"sonic: password received \((\d+) bytes\)|frame not accepted[^\n]*", 11)
    time.sleep(0.3)
    text, _ = tail(LOG1, pos1)
    text = "\n".join(l for l in text.splitlines() if not l.startswith("#P "))
    diag = re.findall(r"sonic: diag[^\n]*", text)
    over = len(re.findall(r"mic: overrun", text))
    phases = re.findall(r"sonic: (Hearing|Waiting|Failed|Receiving\(\d+\))", text)
    last = diag[-1] if diag else ""
    res = "OK  " if (m and m.group(1)) else ("FAIL" if m else "NONE")
    ok += res == "OK  "
    fi = re.search(r"frame (Some\(.*\)|None)", last)
    print(f"{i+1:2d} vol {vol} {res} phases {phases} overruns {over} {m.group(0)[:110] if m else ''} {fi.group(1) if fi and res=='OK  ' else ''}", flush=True)
    if res != "OK  ":
        send(1, "sonicstop")
    time.sleep(9 if rec else 1.5)
print(f"== vol {vol} rate {rate}: {ok}/{n} received")
