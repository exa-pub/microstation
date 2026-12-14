#!/usr/bin/env python3
"""Host side of the Waveshare ESP32-S3-ePaper-1.54's console (USB-Serial-JTAG): the station's,
with the bring-up commands in a `--features bringup` build.

A daemon holds the board's port, appends everything to a log and passes lines from a FIFO, like
ser.py does for the Core2 boards. Boards are addressed by the MAC in their by-id path:
WS=NAME picks WS_MAC_NAME (from the environment or tools/hw/boards.env, see boards.env.example;
default WS=W1), or give WS_MAC=AA:BB:CC:DD:EE:FF directly. State lives in HW_DIR (default
/tmp/ws-hw).

  ws.py run LOG          hold the port (attach without reset), log, take commands from the FIFO
  ws.py send 'line'      one console line
  ws.py reset            chip reset through the USB-Serial-JTAG (RTS pulse), keep logging
  ws.py wifi [FILE]      the `wifi` command plus SSID and password from FILE (default
                         ~/.m5grok-wifi: two lines). Nothing of it is printed.
  ws.py clip LOG WAV     upload a 16 kHz mono 16-bit WAV (`clip`, then `+ BASE64` lines, each
                         acknowledged by the board in LOG) for `say`, `inject`, `duplex`
  ws.py dump LOG WAV [N] the N-th (default: last) `duplex` recording in LOG as a 3-channel WAV
                         (microphone, reference, uplink; 16 kHz)
  ws.py capture LOG FILE [N]  the N-th (default: last) `callcap` dump in LOG as a capture file
                         for tools/callreplay (checked against the dump's length and sum)
  ws.py quit             stop the daemon (before flashing)

On USB-Serial-JTAG, RTS asserted with DTR released resets the chip. The daemon keeps both lines
asserted, as the kernel sets them at open (checked on the board: attaching does not reset it);
pyserial's default (both released one after the other) passes through "RTS without DTR" and
resets the chip at every attach.
"""
import os, sys, time, select, wave, base64

D = os.environ.get("HW_DIR", "/tmp/ws-hw")
os.makedirs(D, exist_ok=True)


def board_config():
    """The environment over tools/hw/boards.env (KEY=VALUE lines; the file is not committed)."""
    cfg = {}
    path = os.path.join(os.path.dirname(os.path.abspath(__file__)), "boards.env")
    if os.path.exists(path):
        for line in open(path):
            k, sep, v = line.strip().partition("=")
            if sep and not k.startswith("#"):
                cfg[k.strip()] = v.strip().strip('"')
    cfg.update(os.environ)
    return cfg


CFG = board_config()
WS = CFG.get("WS", "W1")
MAC = CFG.get("WS_MAC") or CFG.get("WS_MAC_" + WS) or (WS if WS.count(":") == 5 else None)
if not MAC:
    sys.exit("ws.py: no MAC for board %r: set WS_MAC_%s (see tools/hw/boards.env.example) or WS_MAC" % (WS, WS))
PORT = "/dev/serial/by-id/usb-Espressif_USB_JTAG_serial_debug_unit_%s-if00" % MAC
TAG = MAC.replace(":", "")
FIFO = os.path.join(D, "ws-%s.fifo" % TAG)
PIDF = os.path.join(D, "ws-%s.pid" % TAG)


def open_port():
    import serial
    s = serial.Serial()
    s.port = PORT
    s.baudrate = 115200
    s.timeout = 0
    s.write_timeout = 30
    # both asserted, as the kernel sets them when the port is opened: nothing changes
    s.dtr = True
    s.rts = True
    s.open()
    return s


def run(log):
    out = open(log, "ab", buffering=0)
    if not os.path.exists(FIFO):
        os.mkfifo(FIFO)
    fifo = os.open(FIFO, os.O_RDWR | os.O_NONBLOCK)
    with open(PIDF, "w") as f:
        f.write(str(os.getpid()))
    out.write(b"\n==== ws.py attached %s\n" % time.strftime("%H:%M:%S").encode())
    s = None
    pending = b""
    while True:
        if s is None:
            # the port disappears while the chip resets (USB re-enumerates)
            try:
                s = open_port()
                out.write(b"\n==== ws.py port open %s\n" % time.strftime("%H:%M:%S").encode())
            except Exception:
                time.sleep(0.2)
                continue
        try:
            r, _, _ = select.select([s.fileno(), fifo], [], [], 1.0)
            if s.fileno() in r:
                data = s.read(65536)
                if data:
                    out.write(data)
            if fifo in r:
                pending += os.read(fifo, 1 << 20)
                # messages are "LENGTH:" + bytes (binary uploads contain every byte value)
                while b":" in pending:
                    head, rest = pending.split(b":", 1)
                    n = int(head)
                    if len(rest) < n:
                        break
                    msg, pending = rest[:n], rest[n:]
                    if msg == b"!quit":
                        return
                    if msg == b"!reset":
                        s.dtr = False
                        s.rts = True
                        time.sleep(0.1)
                        s.rts = False
                        continue
                    for i in range(0, len(msg), 4096):
                        s.write(msg[i:i + 4096])
                        s.flush()
        except (OSError, Exception) as e:  # noqa: B014 - serial raises its own types
            out.write(b"\n==== ws.py port lost: %s\n" % str(e).encode())
            try:
                s.close()
            except Exception:
                pass
            s = None
            time.sleep(0.2)


def to_daemon(data: bytes):
    fd = os.open(FIFO, os.O_WRONLY)
    msg = b"%d:" % len(data) + data
    while msg:
        k = os.write(fd, msg)
        msg = msg[k:]
    os.close(fd)


def wifi(path):
    with open(os.path.expanduser(path), "rb") as f:
        lines = f.read().splitlines()
    ssid, pw = lines[0].strip(), lines[1].strip() if len(lines) > 1 else b""
    to_daemon(b"wifi\n")
    time.sleep(0.3)
    to_daemon(ssid + b"\n" + pw + b"\n")
    print("wifi: credentials sent (%d + %d bytes)" % (len(ssid), len(pw)))


def clip(log, path):
    import re
    w = wave.open(path, "rb")
    assert (w.getframerate(), w.getnchannels(), w.getsampwidth()) == (16000, 1, 2), \
        "16 kHz mono 16-bit WAV only"
    data = w.readframes(w.getnframes())

    def ack(pos, timeout=3.0):
        t0 = time.time()
        while time.time() - t0 < timeout:
            with open(log, "rb") as f:
                f.seek(pos)
                got = f.read()
            m = re.search(rb"#U (\d+)\r?\n", got)
            if m:
                return int(m.group(1)), pos + m.end()
            time.sleep(0.002)
        return None, pos

    pos = os.path.getsize(log)
    to_daemon(b"clip %d\n" % (len(data) // 2))
    n, pos = ack(pos)
    assert n == 0, "the board did not take `clip` (bring-up build? memory?)"
    for i in range(0, len(data), 90):
        to_daemon(b"+ " + base64.b64encode(data[i:i + 90]) + b"\n")
        n, pos = ack(pos)
        assert n == min(i + 90, len(data)), "lost at byte %d" % i
    print("clip: %d samples sent" % (len(data) // 2))


def dumps_of(log, prefix):
    """The base64 dumps with `prefix` in LOG: [(bytes, length and sum as the board reported them)]."""
    dumps, cur = [], []
    for line in open(log, "rb").read().decode("latin-1").replace("\r", "").split("\n"):
        i = line.find(prefix + " ")
        if i < 0:
            continue
        body = line[i + len(prefix) + 1:].strip()
        if body.startswith("end "):
            f = body.split()
            dumps.append((b"".join(cur), int(f[1]), int(f[4], 16)))
            cur = []
        else:
            cur.append(base64.b64decode(body))
    return dumps


def capture(log, out, nth=-1):
    data, n, want = dumps_of(log, "#C")[nth]
    s = 0
    for b in data:
        s = (s * 31 + b) & 0xFFFFFFFF
    if len(data) != n or s != want:
        sys.exit("capture: the dump is damaged (%d of %d bytes, sum %08x, the board's %08x)" % (len(data), n, s, want))
    open(out, "wb").write(data)
    print("%s: %d bytes" % (out, len(data)))


def dump(log, out, nth=-1):
    dumps, cur = [], []
    for line in open(log, "rb").read().decode("latin-1").replace("\r", "").split("\n"):
        i = line.find("#D ")
        if i < 0:
            continue
        body = line[i + 3:].strip()
        if body.startswith("end "):
            dumps.append(b"".join(cur))
            cur = []
        else:
            cur.append(base64.b64decode(body))
    data = dumps[nth]
    w = wave.open(out, "wb")
    w.setnchannels(3)
    w.setsampwidth(2)
    w.setframerate(16000)
    w.writeframes(data[: len(data) // 6 * 6])
    w.close()
    print("%s: %d frames" % (out, len(data) // 6))


if __name__ == "__main__":
    cmd = sys.argv[1]
    if cmd == "run":
        run(sys.argv[2])
    elif cmd == "send":
        to_daemon(sys.argv[2].encode() + b"\n")
    elif cmd == "reset":
        to_daemon(b"!reset")
    elif cmd == "quit":
        to_daemon(b"!quit")
    elif cmd == "wifi":
        wifi(sys.argv[2] if len(sys.argv) > 2 else "~/.m5grok-wifi")
    elif cmd == "clip":
        clip(sys.argv[2], sys.argv[3])
    elif cmd == "capture":
        capture(sys.argv[2], sys.argv[3], int(sys.argv[4]) if len(sys.argv) > 4 else -1)
    elif cmd == "dump":
        dump(sys.argv[2], sys.argv[3], int(sys.argv[4]) if len(sys.argv) > 4 else -1)
    else:
        print(__doc__)
