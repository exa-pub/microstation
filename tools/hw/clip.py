#!/usr/bin/env python3
"""clip.py LOG WAV: upload a recording (16 kHz mono s16 WAV) to a board with a bring-up build, for
its console command `say [VOLUME]` (the board as a loudspeaker for another board's microphone).
BOARD selects the board as for ser.py, whose daemon must be running with LOG as its log: every
line (`+ BASE64`) is acknowledged by the board with the bytes it holds (`#U n`), so a lost
character is noticed at once."""
import base64, os, re, sys, time, wave

D = os.environ.get("HW_DIR", "/tmp/m5-hw")
BOARD = os.environ.get("BOARD", "1")
LOG, WAV = sys.argv[1], sys.argv[2]
w = wave.open(WAV)
assert (w.getframerate(), w.getnchannels(), w.getsampwidth()) == (16000, 1, 2), "16 kHz mono s16 only"
pcm = w.readframes(w.getnframes())


def send(line):
    fd = os.open(os.path.join(D, "ser%s.fifo" % BOARD), os.O_WRONLY | os.O_NONBLOCK)
    os.write(fd, line.encode() + b"\n")
    os.close(fd)


def ack(pos, timeout=3.0):
    """-> (bytes the board holds, new position in the log), or (None, pos)"""
    t0 = time.time()
    while time.time() - t0 < timeout:
        with open(LOG, "rb") as f:
            f.seek(pos)
            data = f.read()
        m = re.search(rb"#U (\d+)\r?\n", data)
        if m:
            return int(m.group(1)), pos + m.end()
        time.sleep(0.002)
    return None, pos


pos = os.path.getsize(LOG)
send("clip %d" % (len(pcm) // 2))
got, pos = ack(pos)
assert got == 0, "the board did not take `clip` (bring-up build? enough memory?)"
# (a line of 124 characters fits the UART's receive FIFO of 128 whole: nothing is lost even if
# the console task is kept waiting, because the next line is only sent after the acknowledgement)
t0, done, STEP = time.time(), 0, 90
while done < len(pcm):
    piece = pcm[done:done + STEP]
    send("+ " + base64.b64encode(piece).decode())
    got, pos = ack(pos)
    if got != done + len(piece):
        sys.exit("upload out of step at byte %d (the board holds %s): start again" % (done, got))
    done += len(piece)
print("%d samples (%.2f s) uploaded in %.0f s" % (len(pcm) // 2, len(pcm) / 32000, time.time() - t0))
