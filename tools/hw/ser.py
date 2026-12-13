#!/usr/bin/env python3
"""Serial daemon for a board on the bench: the only process that holds its port. It attaches
WITHOUT resetting the board (both modem lines stay asserted), logs everything, and passes console
lines from a FIFO. BOARD=1|2|3 selects the board by the serial number of its USB bridge (HW_SERIAL1, HW_SERIAL2,
HW_SERIAL3, from the environment or tools/hw/boards.env, see boards.env.example); state lives in
HW_DIR (default /tmp/m5-hw).

  ser.py run LOG            hold the port, append everything to LOG (raw), take commands from FIFO
  ser.py send 'line'        send a console line through the daemon
  ser.py reset              pulse EN (the daemon returns to 115200 baud)
  ser.py baud N             change the board's and the daemon's baud rate (dumps: 921600)
  ser.py lines DTR RTS      set the modem lines (0/1)
  ser.py quit               stop the daemon (before flashing)
"""
import os, sys, time, select, termios

D = os.environ.get("HW_DIR", "/tmp/m5-hw")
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


# BOARD=1 (default), 2 or 3: the boards on this bench, by the serial number of their USB bridge
CFG = board_config()
BOARD = CFG.get("BOARD", "1")
SERIAL = CFG.get("HW_SERIAL" + BOARD)
if not SERIAL:
    sys.exit("ser.py: no serial number for board %s: set HW_SERIAL%s (see tools/hw/boards.env.example)" % (BOARD, BOARD))
FIFO = os.path.join(D, "ser%s.fifo" % BOARD)
PIDF = os.path.join(D, "ser%s.pid" % BOARD)
PORT = "/dev/serial/by-id/usb-1a86_USB_Single_Serial_%s-if00" % SERIAL


def run(log):
    import serial
    s = serial.Serial()
    s.port = PORT
    s.baudrate = 115200
    s.timeout = 0
    # Both lines asserted, as the kernel sets them when the port is opened: the auto-reset
    # transistors pull EN low only for RTS without DTR and GPIO0 low only for DTR without RTS,
    # so nothing changes at attach and the board keeps running. (Releasing them one after the
    # other, as pyserial does for dtr=rts=False, passes through "RTS without DTR": a reset.)
    s.dtr = True
    s.rts = True
    while not os.path.exists(PORT):
        time.sleep(0.2)
    time.sleep(0.3)
    s.open()
    if not os.path.exists(FIFO):
        os.mkfifo(FIFO)
    fifo = os.open(FIFO, os.O_RDWR | os.O_NONBLOCK)
    with open(PIDF, "w") as f:
        f.write(str(os.getpid()))
    out = open(log, "ab", buffering=0)
    # LOG.t: "byte offset in LOG, host time in ms" for every piece read from the port — to put
    # the logs of two boards (each with its own clock) on one time axis
    stamps = open(log + ".t", "a", buffering=1)
    out.write(b"\n==== ser.py attached %s (no reset)\n" % time.strftime("%H:%M:%S").encode())
    pending = b""
    try:
        while True:
            r, _, _ = select.select([s.fileno(), fifo], [], [], 1.0)
            if s.fileno() in r:
                data = s.read(65536)
                if data:
                    stamps.write("%d %d\n" % (out.tell(), time.time() * 1000))
                    out.write(data)
            if fifo in r:
                pending += os.read(fifo, 65536)
                while b"\n" in pending:
                    line, pending = pending.split(b"\n", 1)
                    if line == b"!quit":
                        return
                    elif line == b"!reset":
                        out.write(b"\n==== reset %s\n" % time.strftime("%H:%M:%S").encode())
                        s.baudrate = 115200
                        s.dtr = False
                        time.sleep(0.15)
                        s.dtr = True
                    elif line.startswith(b"!baud "):
                        s.baudrate = int(line.split()[1])
                        out.write(b"\n==== baud %d\n" % s.baudrate)
                    elif line.startswith(b"!lines "):
                        _, d, r_ = line.split()
                        s.dtr = d == b"1"
                        s.rts = r_ == b"1"
                        out.write(b"\n==== lines dtr=%s rts=%s\n" % (d, r_))
                    elif line.startswith(b"!slow "):
                        # send with a gap between characters (the console reads 32 bytes at a time)
                        for ch in line[6:] + b"\r\n":
                            s.write(bytes([ch]))
                            s.flush()
                            time.sleep(0.002)
                    else:
                        s.write(line + b"\r\n")
                        s.flush()
    finally:
        s.close()
        os.close(fifo)
        try:
            os.unlink(PIDF)
        except OSError:
            pass


def tell(line):
    if not os.path.exists(PIDF):
        sys.exit("daemon not running")
    fd = os.open(FIFO, os.O_WRONLY | os.O_NONBLOCK)
    os.write(fd, line.encode() + b"\n")
    os.close(fd)


if __name__ == "__main__":
    cmd = sys.argv[1]
    if cmd == "run":
        run(sys.argv[2])
    elif cmd == "send":
        tell(" ".join(sys.argv[2:]))
    elif cmd == "reset":
        tell("!reset")
    elif cmd == "baud":
        tell("baud " + sys.argv[2])
        time.sleep(0.3)
        tell("!baud " + sys.argv[2])
    elif cmd == "lines":
        tell("!lines %s %s" % (sys.argv[2], sys.argv[3]))
    elif cmd == "quit":
        tell("!quit")
        for _ in range(50):
            if not os.path.exists(PIDF):
                break
            time.sleep(0.1)
