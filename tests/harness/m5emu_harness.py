#!/usr/bin/env python3
"""Stdlib-only test harness for m5emu (https://github.com/exa-pub/m5emu).

Starts the emulator on a free port, captures the firmware's UART0 log, drives the HTTP API and the
WebSocket (console, display frames, speaker audio, microphone injection), converts screenshots to
PNG. No third-party modules. See docs/development.md.

    from m5emu_harness import Emu
    with Emu(["0x1000:bootloader.bin", "0x8000:partitions.bin", "0x10000:app.bin"]) as emu:
        emu.wait_log("boot ok", timeout=30)
        emu.tap(160, 120)
        emu.screenshot_png("shot.png")
        emu.mic_play_wav("chirp.wav")        # into the PDM microphone (run WITHOUT --fast)
        pcm, rate, ch = emu.speaker_take()   # what the firmware played
"""
import base64, json, os, re, socket, struct, subprocess, threading, time, urllib.request, wave, zlib

M5EMU = os.environ.get("M5EMU", "m5emu")

# glasses mounted upside down that m5emu shows, and touches, as their controller scans them: the
# pictures taken here are turned, and so are the touches
UPSIDE_DOWN = {"atoms3r-echo-pyramid", "esp32-p4-wifi6-touch-lcd-7b"}
# ... but not the touches here: on the board the touch panel's axes are the turned picture's, in
# m5emu v0.6.0 the controller's. A touch goes in where the firmware is to read it.
TOUCH_NOT_TURNED = {"esp32-p4-wifi6-touch-lcd-7b"}


def free_port():
    s = socket.socket(); s.bind(("127.0.0.1", 0)); p = s.getsockname()[1]; s.close(); return p


class WS:
    """Minimal RFC 6455 client: enough for m5emu's socket (no extensions, no fragmentation on send)."""
    def __init__(self, host, port):
        self.s = socket.create_connection((host, port))
        self.s.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
        key = base64.b64encode(os.urandom(16)).decode()
        # No Origin header: the emulator trusts native clients without one.
        self.s.sendall((f"GET / HTTP/1.1\r\nHost: {host}:{port}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n"
                        f"Sec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n\r\n").encode())
        self.buf = b""
        while b"\r\n\r\n" not in self.buf:
            d = self.s.recv(4096)
            if not d: raise ConnectionError("websocket handshake failed")
            self.buf += d
        head, self.buf = self.buf.split(b"\r\n\r\n", 1)
        if b" 101 " not in head.split(b"\r\n")[0]: raise ConnectionError(head.decode(errors="replace"))
        self.wlock = threading.Lock()

    def _read(self, n):
        while len(self.buf) < n:
            d = self.s.recv(65536)
            if not d: raise ConnectionError("closed")
            self.buf += d
        out, self.buf = self.buf[:n], self.buf[n:]
        return out

    def recv(self):
        """-> (opcode, payload): 1 = text, 2 = binary."""
        while True:
            h = self._read(2)
            op, n = h[0] & 0x0f, h[1] & 0x7f
            if n == 126: n = struct.unpack(">H", self._read(2))[0]
            elif n == 127: n = struct.unpack(">Q", self._read(8))[0]
            data = self._read(n)
            if op == 8: raise ConnectionError("closed by server")
            if op in (1, 2): return op, data

    def send(self, data, binary=False):
        mask = os.urandom(4)
        n = len(data)
        head = bytes([0x80 | (2 if binary else 1)])
        if n < 126: head += bytes([0x80 | n])
        elif n < 65536: head += bytes([0x80 | 126]) + struct.pack(">H", n)
        else: head += bytes([0x80 | 127]) + struct.pack(">Q", n)
        # XOR-mask the payload (clients must mask)
        masked = (int.from_bytes(data, "little") ^ int.from_bytes((mask * (n // 4 + 1))[:n], "little")).to_bytes(n, "little") if n else b""
        with self.wlock: self.s.sendall(head + mask + masked)

    def close(self):
        try: self.s.close()
        except OSError: pass


def png_from_rgb(w, h, rgb):
    """bytes RGB888 -> PNG bytes."""
    raw = b"".join(b"\0" + rgb[y * w * 3:(y + 1) * w * 3] for y in range(h))
    def chunk(t, d): return struct.pack(">I", len(d)) + t + d + struct.pack(">I", zlib.crc32(t + d))
    return b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", struct.pack(">IIBBBBB", w, h, 8, 2, 0, 0, 0)) + chunk(b"IDAT", zlib.compress(raw, 6)) + chunk(b"IEND", b"")


def bmp_to_rgb(bmp):
    """The emulator's 24-bit top-down BMP -> (w, h, bytes RGB888)."""
    off, w, h = struct.unpack_from("<I", bmp, 10)[0], *struct.unpack_from("<ii", bmp, 18)
    top_down, h = h < 0, abs(h)
    row = (w * 3 + 3) & ~3
    out = bytearray()
    for y in range(h):
        yy = y if top_down else h - 1 - y
        line = bmp[off + yy * row: off + yy * row + w * 3]
        for i in range(0, len(line), 3): out += bytes((line[i + 2], line[i + 1], line[i]))
    return w, h, bytes(out)


class Emu:
    def __init__(self, images, device=None, port=None, args=(), log_path=None, connect_ws=True, fast=False):
        """images: list of command-line image arguments ("merged.bin", "0x10000:app.bin", ...);
        `device`: m5emu's device (default $STATION_DEVICE, else the Core2 v1.3; another board's
        console: $STATION_CONSOLE)."""
        device = device or os.environ.get("STATION_DEVICE", "core2-v1.3")
        self.upside_down = device in UPSIDE_DOWN
        self.touch_turned = self.upside_down and device not in TOUCH_NOT_TURNED
        self.port = port or free_port()
        self.base = f"http://127.0.0.1:{self.port}"
        cmd = [M5EMU, "--device", device, "--port", str(self.port), *(["--fast"] if fast else []), *args, *images]
        self.cmd = cmd
        self.uart = bytearray()          # the firmware's UART0 output (the emulator's stdout)
        # a co-processor's console lines ("[uart0] ..." on m5emu's stdout) come whole, in the
        # middle of the main chip's: kept in the log file, left out of `uart`
        self._coproc = "--coprocessor" in args
        self._pend = b""
        self.emu_log = []                # the emulator's own "[emu] ..." lines (its stderr)
        self.ws_serial = bytearray()     # UART0 as delivered over the WebSocket
        self.frames = 0                  # display frames seen on the WebSocket
        self.last_frame = None           # (w, h, rgb565 bytes)
        self.audio = []                  # (rate, channels, bytes of interleaved i16le)
        self.blobs = {}                  # replies to "get" (flash / sd dumps) by request id
        self.state = None                # latest state message
        self._st = self._st_prev = None  # (emulated time, wall time) of the last two state messages
        self.lock = threading.Condition()
        self.log_file = open(log_path, "wb") if log_path else None
        self.t0 = time.time()
        self.proc = subprocess.Popen(cmd, stdout=subprocess.PIPE, stderr=subprocess.PIPE, stdin=subprocess.DEVNULL)
        threading.Thread(target=self._pump_out, daemon=True).start()
        threading.Thread(target=self._pump_err, daemon=True).start()
        self.ws = None
        self._wait_http()
        if connect_ws:
            self.ws = WS("127.0.0.1", self.port)
            threading.Thread(target=self._pump_ws, daemon=True).start()

    # ------------------------------------------------------------ process plumbing
    def _pump_out(self):
        while True:
            d = self.proc.stdout.read1(65536)
            if not d: break
            if self.log_file: self.log_file.write(d); self.log_file.flush()
            if self._coproc: d = self._main_chip(d)
            with self.lock: self.uart += d; self.lock.notify_all()

    def _main_chip(self, d):
        """`d` without the co-processor's lines; a line not yet complete waits for the rest."""
        buf, out, tag = self._pend + d, b"", b"[uart0]"
        while True:
            i = buf.find(tag)
            if i < 0:
                # (the end may be the start of a tag)
                keep = next((k for k in range(len(tag) - 1, 0, -1) if buf.endswith(tag[:k])), 0)
                out, self._pend = out + buf[:len(buf) - keep], buf[len(buf) - keep:]
                return out
            end = buf.find(b"\n", i)
            if end < 0:
                out, self._pend = out + buf[:i], buf[i:]
                return out
            out, buf = out + buf[:i], buf[end + 1:]

    def _pump_err(self):
        for line in self.proc.stderr:
            with self.lock: self.emu_log.append(line.decode(errors="replace").rstrip()); self.lock.notify_all()

    def _pump_ws(self):
        try:
            while True:
                op, data = self.ws.recv()
                with self.lock:
                    if op == 1:
                        m = json.loads(data)
                        if m.get("t") == "serial" and m.get("src") == "uart0": self.ws_serial += m["data"].encode()
                        elif m.get("t") == "state": self.state = m; self._st_prev, self._st = self._st, (m["time"], time.time())
                    elif data[:1] == b"\x01":
                        w, h = struct.unpack_from("<HH", data, 1); self.last_frame = (w, h, data[5:]); self.frames += 1
                    elif data[:1] == b"\x02":
                        rate, ch = struct.unpack_from("<IB", data, 1); self.audio.append((rate, ch, data[6:]))
                    elif data[:1] == b"\x08":
                        self.blobs[struct.unpack_from("<I", data, 1)[0]] = data[5:]
                    self.lock.notify_all()
        except (ConnectionError, OSError):
            pass

    def _wait_http(self, timeout=10):
        end = time.time() + timeout
        while time.time() < end:
            if self.proc.poll() is not None: raise RuntimeError(f"m5emu exited: {self.emu_log}")
            try:
                # /api/state and /api/device answer 200 with an EMPTY body until the first state
                # message has been published (up to ~0.1 s after start): wait for real JSON
                if urllib.request.urlopen(self.base + "/api/state", timeout=1).read().startswith(b"{"): return
            except OSError: pass
            time.sleep(0.02)
        raise TimeoutError("m5emu did not start listening")

    def close(self):
        if self.ws: self.ws.close()
        if self.proc.poll() is None:
            self.proc.terminate()
            try: self.proc.wait(3)
            except subprocess.TimeoutExpired: self.proc.kill()
        if self.log_file: self.log_file.close()

    def __enter__(self): return self
    def __exit__(self, *a): self.close()

    # ------------------------------------------------------------ HTTP API
    def get(self, path, raw=False):
        d = urllib.request.urlopen(self.base + path, timeout=5).read()
        return d if raw else json.loads(d)

    def post(self, path, body, ctype="application/json"):
        if isinstance(body, (dict, list)): body = json.dumps(body).encode()
        req = urllib.request.Request(self.base + path, data=body, headers={"Content-Type": ctype}, method="POST")
        return json.loads(urllib.request.urlopen(req, timeout=30).read())

    def command(self, **msg): return self.post("/api/command", msg)
    def board(self, **cmd): return self.command(t="board", cmd=cmd)
    def get_state(self): return self.get("/api/state")
    def emu_time(self): return self.get_state()["time"]

    def touch(self, x, y, down):
        if self.touch_turned:
            w, h = struct.unpack_from("<ii", self.screenshot_bmp(), 18)
            x, y = w - 1 - x, abs(h) - 1 - y
        self.command(t="touch", x=x, y=y, down=1 if down else 0)
    def tap(self, x, y, hold=0.12):
        """A tap. `hold` is emulated seconds; the emulator itself guarantees at least 60 ms."""
        self.touch(x, y, True); self.sleep_emu(hold); self.touch(x, y, False)
    def swipe(self, x0, y0, x1, y1, duration=0.3, steps=10):
        for i in range(steps + 1):
            self.touch(round(x0 + (x1 - x0) * i / steps), round(y0 + (y1 - y0) * i / steps), True)
            self.sleep_emu(duration / steps)
        self.touch(x1, y1, False)
    def key(self, name, hold=0.15):
        """`power` (AXP192 PEK), or A/B/C: on a Core2 those are touch areas at y=262 — use tap(55|160|265, 262)."""
        self.board(t="key", name=name, down=True); self.sleep_emu(hold); self.board(t="key", name=name, down=False)
    # (the console: UART0, or $STATION_CONSOLE: `usb` on an S3 with its USB Serial/JTAG console)
    def serial(self, line, src=None):     # a newline is appended
        self.command(t="serial", line=line, src=src or os.environ.get("STATION_CONSOLE", "uart0"))
    def serial_raw(self, data, src=None):     # bytes as given
        self.command(t="key", data=data, src=src or os.environ.get("STATION_CONSOLE", "uart0"))
    def reset(self): self.command(t="reset")
    def pause(self): self.command(t="run", action="pause")
    def resume(self): self.command(t="run", action="resume")
    def flash(self, data, offset=None):
        """Write an image and power-cycle. offset None: placed by kind (merged at 0, app at 0x10000)."""
        return self.post("/api/firmware" + (f"?offset={offset:#x}" if offset is not None else ""), data, "application/octet-stream")
    def sd_image(self, data): return self.post("/api/sd", data, "application/octet-stream")
    def download(self, what="flash", timeout=20):
        """The whole flash (16 MiB) or the storage card ("sd") as bytes, as they are right now."""
        rid = int(time.time() * 1000) & 0x7fffffff
        self.ws.send(json.dumps({"t": "get", "what": what, "id": rid}).encode())
        end = time.time() + timeout
        with self.lock:
            while rid not in self.blobs:
                if time.time() > end: raise TimeoutError(f"no {what} dump")
                self.lock.wait(0.2)
            return self.blobs.pop(rid)

    def screenshot_bmp(self): return self.get("/api/screenshot.bmp", raw=True)
    def screenshot_rgb(self): return self.rgb_of(self.screenshot_bmp())
    def rgb_of(self, bmp):
        w, h, rgb = bmp_to_rgb(bmp)
        if self.upside_down:
            back = rgb[::-1]          # (the pixels in reverse, each BGR)
            rgb = bytearray(back)
            rgb[0::3], rgb[2::3] = back[2::3], back[0::3]
            rgb = bytes(rgb)
        return w, h, rgb
    def screenshot_png(self, path):
        w, h, rgb = self.screenshot_rgb()
        with open(path, "wb") as f: f.write(png_from_rgb(w, h, rgb))
        return w, h
    def wait_screen_stable(self, quiet=0.3, timeout=10):
        """Wait until the picture has not changed for `quiet` seconds of wall time; returns (w, h, rgb)."""
        end = time.time() + timeout
        last, since = self.screenshot_bmp(), time.time()
        while time.time() < end:
            time.sleep(0.05)
            cur = self.screenshot_bmp()
            if cur != last: last, since = cur, time.time()
            elif time.time() - since >= quiet: return self.rgb_of(cur)
        raise TimeoutError("the screen keeps changing")

    # ------------------------------------------------------------ time
    def sleep_emu(self, seconds, timeout=None):
        """Wait until the device's clock has advanced by `seconds` (state refreshes at 10 Hz of wall time)."""
        target = self.emu_time() + seconds
        end = time.time() + (timeout or max(10.0, seconds * 20))
        while time.time() < end:
            if self.emu_time() >= target: return
            time.sleep(min(0.02, max(0.002, seconds / 4)))
        raise TimeoutError(f"emulated time did not advance by {seconds}s")

    # ------------------------------------------------------------ logs
    def log_text(self): return self.uart.decode(errors="replace")
    def wait_log(self, pattern, timeout=30, start=0):
        """Wait (wall-clock timeout) until UART0 output matches regex `pattern`; returns the match."""
        rx = re.compile(pattern.encode() if isinstance(pattern, str) else pattern)
        end = time.time() + timeout
        with self.lock:
            while True:
                m = rx.search(self.uart, start)
                if m: return m
                left = end - time.time()
                if left <= 0 or self.proc.poll() is not None:
                    raise TimeoutError(f"{pattern!r} not in UART0 output; tail: {bytes(self.uart[-400:])!r}")
                self.lock.wait(min(left, 0.2))
    def wait_frames(self, n=1, timeout=30):
        end = time.time() + timeout
        while time.time() < end:
            if self.get_state()["frames"] >= n: return
            time.sleep(0.05)
        raise TimeoutError("no display frames")

    # ------------------------------------------------------------ audio
    def speaker_take(self):
        """Everything the firmware played since the last call: (bytes i16le interleaved, rate, channels)."""
        with self.lock: chunks, self.audio = self.audio, []
        if not chunks: return b"", 0, 0
        return b"".join(c[2] for c in chunks), chunks[-1][0], chunks[-1][1]
    def speaker_save_wav(self, path):
        pcm, rate, ch = self.speaker_take()
        if not pcm: return 0
        with wave.open(path, "wb") as w: w.setnchannels(ch); w.setsampwidth(2); w.setframerate(rate); w.writeframes(pcm)
        return len(pcm) // 2 // ch

    def mic_send(self, rate, pcm_i16le):
        """One chunk of mono i16le into the microphone (binary frame type 3)."""
        self.ws.send(b"\x03" + struct.pack("<I", rate) + pcm_i16le, binary=True)
    def emu_now(self):
        """Emulated time now, extrapolated between the 10 Hz state messages of the WebSocket."""
        with self.lock: cur, prev = self._st, self._st_prev
        if cur is None: return self.emu_time()
        (t1, w1) = cur
        rate = 1.0
        if prev is not None and w1 - prev[1] > 0.02: rate = max(0.0, (t1 - prev[0]) / (w1 - prev[1]))
        return t1 + min(time.time() - w1, 0.3) * rate

    def mic_play(self, rate, pcm_i16le, chunk_ms=20, lead=0.10):
        """Stream mono i16le to the microphone at the pace of *emulated* time; returns when all is sent.

        The emulator keeps only ~250 ms of microphone audio (older samples are dropped), at most 32
        queued WebSocket chunks, and consumes them at the device's sample clock. So a recording must
        be streamed at the pace of the device's clock, not sent in one go: 20 ms chunks, kept `lead`
        seconds ahead of the emulated clock."""
        n = int(rate * chunk_ms / 1000) * 2
        t0 = self.emu_now()
        sent = 0.0   # seconds of audio sent
        for off in range(0, len(pcm_i16le), n):
            while sent - (self.emu_now() - t0) > lead: time.sleep(0.003)
            chunk = pcm_i16le[off:off + n]
            self.mic_send(rate, chunk)
            sent += len(chunk) / 2 / rate
        while sent - (self.emu_now() - t0) > 0: time.sleep(0.003)      # let the tail be consumed
    @staticmethod
    def unswap_pairs(pcm_i16le):
        """Undo the pairwise sample swap in audio captured from firmware that packs 16-bit mono I2S the
        way real classic-ESP32 hardware needs it (M5Unified does); the emulator plays memory order."""
        b = bytearray(pcm_i16le[:len(pcm_i16le) & ~3])
        b[0::4], b[1::4], b[2::4], b[3::4] = b[2::4], b[3::4], b[0::4], b[1::4]
        return bytes(b)

    def mic_play_wav(self, path, **kw):
        with wave.open(path, "rb") as w:
            assert w.getsampwidth() == 2, "16-bit PCM WAV expected"
            rate, ch, pcm = w.getframerate(), w.getnchannels(), w.readframes(w.getnframes())
        if ch == 2:   # downmix: the microphone is mono
            s = struct.unpack(f"<{len(pcm) // 2}h", pcm)
            pcm = struct.pack(f"<{len(s) // 2}h", *[(s[i] + s[i + 1]) // 2 for i in range(0, len(s), 2)])
        self.mic_play(rate, pcm, **kw)


if __name__ == "__main__":
    import sys
    with Emu(sys.argv[1:], log_path="uart0.log") as emu:
        emu.wait_frames(1, timeout=60)
        emu.sleep_emu(1.0)
        emu.tap(160, 120)
        print(emu.screenshot_png("screen.png"), json.dumps(emu.get_state())[:300])
        print(emu.log_text()[-500:])
