"""Test rig for the station firmware in m5emu: one emulator per test, eyes (screenshots searched
for text and QR codes with the host simulator's tools), a mouth (the acoustic password encoder)
and a time server. Standard library only.

Everything waits on log lines or on the picture, never on wall-clock guesses: the emulator runs
anywhere between 0.1x and 1x real time depending on the load of the host.
"""
import shutil
import http.server, os, re, socket, ssl, struct, subprocess, sys, threading, time, wave, random

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(os.path.dirname(HERE))
sys.path.insert(0, HERE)
import board
import m5emu_harness
from m5emu_harness import Emu

# the board's device and console for every emulator of these suites (tests/harness/board.py)
os.environ.setdefault("STATION_DEVICE", board.DEVICE)
os.environ.setdefault("STATION_CONSOLE", board.CONSOLE)

HOSTSIM = os.environ.get("HOSTSIM", os.path.join(ROOT, ".target/host/release/hostsim"))
SONIC_CLI = os.environ.get("SONIC_CLI", os.path.join(ROOT, ".target/host/release/examples/sonic_cli"))
IMAGE = os.environ.get("STATION_IMAGE", os.path.join(ROOT, "firmware/target/firmware-test.bin"))
EVIDENCE = os.environ.get("EVIDENCE", os.path.join(ROOT, "tests/evidence"))

# where the emulated device reaches this host (docker0), and the ports reserved for these tests
HOST_ADDR = os.environ.get("STATION_TEST_HOST", "172.17.0.1")
TIME_PORT = int(os.environ.get("STATION_TIME_PORT", "18180"))
PORT_BASE = 18110

# the wall-clock time the test time server reports: recognisably not "now"
FAKE_UNIX = 1926318600          # 2031-01-16 08:30:00 UTC
FAKE_DATE = "Thu, 16 Jan 2031 08:30:00 GMT"

AP_SSID, AP_PASSWORD = "M5EMU", "m5emu-wifi"

# A quiet room on m5emu's scale (full scale: 94 dB SPL): a Core2's digital microphone, 26 dB below
# it, hears the -76 dBFS of the quietest real one. m5emu's room is silent, and that microphone's
# own noise (-87 dBFS) is what the uplink's level control takes for a muted microphone. The codecs'
# microphones have a real room's level by themselves.
ROOM_RMS = 104 if board.SOC == "esp32" else 0


class TimeServer:
    """Answers every request with 204 and a fixed `Date`, and counts the requests."""
    def __init__(self, addr=HOST_ADDR, port=TIME_PORT):
        outer = self
        self.hits = 0

        class H(http.server.BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"
            def _answer(self):
                outer.hits += 1
                self.send_response_only(204)
                self.send_header("Date", FAKE_DATE)
                self.send_header("Content-Length", "0")
                self.send_header("Connection", "close")
                self.end_headers()
            do_HEAD = do_GET = _answer
            def log_message(self, *a): pass

        self.srv = http.server.ThreadingHTTPServer((addr, port), H)
        threading.Thread(target=self.srv.serve_forever, daemon=True).start()

    def close(self): self.srv.shutdown()


CERTS = os.environ.get("STATION_TEST_CERTS", os.path.join(ROOT, "tests/.certs"))
TLS_PORT, ROGUE_PORT = 18181, 18182


class TlsServer:
    """An HTTPS server answering 200 to everything, with a certificate from tests/.certs."""
    def __init__(self, port, cert, addr=HOST_ADDR):
        class H(http.server.BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"
            def _answer(self):
                self.send_response_only(200)
                self.send_header("Content-Length", "0")
                self.send_header("Connection", "close")
                self.end_headers()
            do_HEAD = do_GET = _answer
            def log_message(self, *a): pass

        ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        ctx.load_cert_chain(os.path.join(CERTS, cert + ".pem"), os.path.join(CERTS, cert + ".key"))
        ctx.set_alpn_protocols(["http/1.1"])
        self.srv = http.server.ThreadingHTTPServer((addr, port), H)
        self.srv.socket = ctx.wrap_socket(self.srv.socket, server_side=True)
        threading.Thread(target=self.srv.serve_forever, daemon=True).start()

    def close(self): self.srv.shutdown()


class Failure(AssertionError):
    pass


def hostsim(*args):
    """Run a hostsim tool on a screenshot. The binary may be replaced by a rebuild while a test
    runs (it shares its sources with the UI): a failed start is tried again for a few seconds."""
    end = time.time() + 20
    while True:
        try:
            return subprocess.run([HOSTSIM, *args], capture_output=True, text=True)
        except OSError:
            if time.time() > end: raise
            time.sleep(0.5)


def evidence_dir(name, wipe=True):
    """The evidence directory of a test, emptied unless told otherwise."""
    path = os.path.join(EVIDENCE, name)
    os.makedirs(path, exist_ok=True)
    if wipe:
        for f in os.listdir(path):
            entry = os.path.join(path, f)
            # (the update tests keep their update server's files in a directory here)
            if os.path.isdir(entry) and not os.path.islink(entry): shutil.rmtree(entry)
            else: os.remove(entry)
    return path


def plain(text):
    """Log text without the ANSI colour escapes the firmware's logger adds (bytes or str -> str)."""
    if isinstance(text, (bytes, bytearray)): text = bytes(text).decode(errors="replace")
    return re.sub(r"\x1b\[[0-9;]*m", "", text)


class Rig:
    """One emulator instance and the evidence directory of one test."""
    def __init__(self, name, port, image=None, flash=None, fast=False, args=(), wipe=True, shots=0):
        """`wipe=False` keeps what is already in the evidence directory (a second emulator of the
        same test, or files a helper process writes there); `shots` continues the numbering."""
        self.name = name
        self.dir = evidence_dir(name, wipe)
        self.shots = shots
        images = [image or IMAGE] if flash is None else []
        extra = list(args) + board.EMU_ARGS + (["--flash", flash] if flash else [])
        self.emu = Emu(images, port=port, args=extra, log_path=os.path.join(self.dir, "uart0.log"), fast=fast)
        self.log_pos = 0

    def close(self):
        try:
            with open(os.path.join(self.dir, "emu.log"), "w") as f:
                f.write("\n".join(self.emu.emu_log) + "\n")
        finally:
            self.emu.close()

    def __enter__(self): return self
    def __exit__(self, *a): self.close()

    # ---------------------------------------------------------------- log
    def wait_log(self, pattern, timeout=120, since=None):
        """Wait for a log line matching `pattern` printed after the previous match — or, with
        `since` (a `mark()`), anywhere after that point, leaving the running position alone."""
        try:
            m = self.emu.wait_log(pattern, timeout=timeout, start=self.log_pos if since is None else since)
        except TimeoutError:
            tail = plain(self.emu.log_text()[-1500:])
            raise Failure(f"[{self.name}] no log line matching {pattern!r} within {timeout} s; tail:\n{tail}") from None
        if since is None: self.log_pos = m.end()
        return m

    def mark(self):
        """The current end of the log, for `wait_log(since=)` and `log_plain()`."""
        return len(self.emu.uart)

    def log_plain(self, since=0):
        """The log from a `mark()` on, without colour escapes."""
        return plain(bytes(self.emu.uart[since:]))

    def log_since(self, pos=0): return self.emu.log_text()[pos:]

    def expect_no_log(self, pattern, since=0):
        m = re.search(pattern, self.emu.log_text()[since:])
        if m: raise Failure(f"[{self.name}] unexpected log line: {m.group(0)!r}")

    # ---------------------------------------------------------------- picture
    def shot(self, label):
        """Save the screen as evidence; returns the path."""
        self.shots += 1
        path = os.path.join(self.dir, f"{self.shots:02d}_{label}.png")
        self.emu.screenshot_png(path)
        return path

    def _peek(self):
        path = os.path.join(self.dir, ".peek.png")
        self.emu.screenshot_png(path)
        return path

    def find_text(self, text, path=None):
        """Rectangles (x, y, w, h) where `text` is on the screen, top to bottom."""
        out = hostsim("find-text", path or self._peek(), text)
        return [tuple(int(v) for v in line.split()) for line in out.stdout.splitlines() if line.strip()]

    def sees(self, text): return bool(self.find_text(text))

    def wait_text(self, text, timeout=60):
        end = time.time() + timeout
        while True:
            hits = self.find_text(text)
            if hits: return hits
            if time.time() > end:
                self.shot("missing_" + re.sub(r"\W+", "_", text)[:24])
                raise Failure(f"[{self.name}] {text!r} did not appear on the screen within {timeout} s")
            time.sleep(0.2)

    def wait_no_text(self, text, timeout=60):
        end = time.time() + timeout
        while self.sees(text):
            if time.time() > end: raise Failure(f"[{self.name}] {text!r} is still on the screen after {timeout} s")
            time.sleep(0.2)

    def tap_text(self, text, timeout=60):
        x, y, w, h = self.wait_text(text, timeout)[0]
        self.emu.tap(x + w // 2, y + h // 2)

    def tap_row(self, text, x, timeout=60):
        """Tap at column `x` of the row that carries `text` (a stepper button)."""
        _, y, _, h = self.wait_text(text, timeout)[0]
        self.emu.tap(x, y + h // 2)

    def scroll_to_text(self, text, tries=12, up=False):
        """Scroll the list until `text` is fully visible (`up`: towards the top of the list)."""
        a, b = (80, 180) if up else (180, 80)
        for _ in range(tries):
            hits = self.find_text(text)
            if hits and hits[0][1] + hits[0][3] < 228: return hits
            self.emu.swipe(160, a, 160, b, duration=0.3)
            self.emu.sleep_emu(0.15)
            self.emu.touch(160, b, False)
            self.settle()
        self.shot("no_" + re.sub(r"\W+", "_", text)[:24])
        raise Failure(f"[{self.name}] {text!r} did not scroll into view")

    def settle(self, timeout=20):
        try: self.emu.wait_screen_stable(quiet=0.4, timeout=timeout)
        except TimeoutError: pass

    def key(self, name):
        """The touch zones below the screen: A, B, C."""
        self.emu.tap({"A": 55, "B": 160, "C": 265}[name], 262)

    def read_qr(self, path=None):
        out = hostsim("qr", path or self._peek())
        if out.returncode != 0: raise Failure(f"[{self.name}] no QR code on the screen: {out.stderr.strip()}")
        return out.stdout.strip()

    # ---------------------------------------------------------------- sound
    def password_wav(self, url, password, label="password", extra=()):
        """The WAV a phone would play for `password` after scanning `url` (kept as evidence)."""
        path = os.path.join(self.dir, f"{label}.wav")
        subprocess.run([SONIC_CLI, "encode", url, password, path, *extra], check=True, capture_output=True)
        return path

    def play(self, wav_path, room=False):
        """Play a WAV into the microphone at the pace of emulated time; `room`: in a quiet room
        (ROOM_RMS), as a voice detector needs it."""
        if not (room and ROOM_RMS):
            return self.emu.mic_play_wav(wav_path)
        with wave.open(wav_path, "rb") as w:
            assert (w.getsampwidth(), w.getnchannels()) == (2, 1), "a mono 16-bit WAV expected"
            rate, pcm = w.getframerate(), w.readframes(w.getnframes())
        hum = noise(len(pcm) / 2 / rate + 0.01, amp=round(ROOM_RMS * 3 ** 0.5), rate=rate)
        self.play_pcm([max(-32768, min(32767, s + n)) for s, n in zip(struct.unpack(f"<{len(pcm) // 2}h", pcm), hum)], rate)

    def speaker_capture(self):
        """What the device played since the last call: (samples of the first channel, rate)."""
        pcm, rate, ch = self.emu.speaker_take()
        if not pcm: return [], 0
        s = struct.unpack(f"<{len(pcm) // 2}h", pcm)
        return list(s[::max(ch, 1)]), rate

    def play_pcm(self, samples, rate=16000):
        self.emu.mic_play(rate, struct.pack(f"<{len(samples)}h", *samples))

    def say(self, url, password, label="password", extra=(), tries=3):
        """Play the password sound until the station has received a password (returns how many
        times it was played). Like a person, the rig presses "play" again when the station says
        the transfer failed: under host load the emulated microphone can lose samples, and the
        receiver is built to combine repeated attempts."""
        wav = self.password_wav(url, password, label, extra)
        for attempt in range(1, tries + 1):
            mark = len(self.emu.log_text())
            self.play(wav)
            end = time.time() + 60
            while time.time() < end:
                text = self.emu.log_text()[mark:]
                if "sonic: password received" in text:
                    self.plays = getattr(self, "plays", 0) + attempt
                    return attempt
                if "sonic: frame not accepted" in text: break
                if "sonic: Waiting" in text and "sonic: Hearing" in text: break
                time.sleep(0.2)
            print(f"[{self.name}] the password sound was not received (attempt {attempt}), playing it again", flush=True)
        raise Failure(f"[{self.name}] the password was not received after {tries} plays")

    # ---------------------------------------------------------------- flows
    def open_sonic(self, ssid=AP_SSID):
        """From the network list: tap the network, wait for the QR; returns the session URL."""
        self.wait_log(r"wifi: scan done", timeout=120)
        self.tap_text(ssid)
        self.wait_log(r"sonic: session \d+ listening", timeout=60)
        self.wait_text("Listening", timeout=60)
        self.settle()
        # (a round glass says so before the code has come from the other core)
        end = time.time() + 30
        while hostsim("qr", self._peek()).returncode != 0 and time.time() < end: time.sleep(0.2)
        return self.read_qr()

    def wait_online(self, timeout=180):
        m = self.wait_log(r'wifi: connected ssid="([^"]*)" ip=(\d+\.\d+\.\d+\.\d+) ', timeout=timeout)
        self.wait_log(r"ui: route Home", timeout=120)
        return m.group(1).decode(), m.group(2).decode()

    def mem(self):
        """Ask the firmware's console for its heaps: (internal free, internal min, psram free, psram min)."""
        self.emu.serial("mem")
        m = self.wait_log(r"MEM console\s+internal free\s+(\d+) \(min\s+(\d+)\)\s+psram free\s+(\d+) \(min\s+(\d+)\)", timeout=60)
        return tuple(int(m.group(i)) for i in range(1, 5))

    # ---------------------------------------------------------------- final checks
    def check_health(self, reboots=0, panics=0):
        st = self.emu.get_state()
        text = self.emu.log_text()
        problems = []
        if text.count("= PANIC =") != panics: problems.append(f"{text.count('= PANIC =')} panic(s), expected {panics}")
        if not st["running"]: problems.append("the CPU stopped")
        if st["reboots"] != reboots: problems.append(f"{st['reboots']} resets, expected {reboots}")
        bad = [l for l in self.emu.emu_log if "stopped:" in l or "not implemented" in l]
        if bad: problems.append("emulator: " + "; ".join(bad[:3]))
        if problems: raise Failure(f"[{self.name}] " + "; ".join(problems))
        return st


def png_to_rgb(data):
    """A PNG file (8 bits per channel, grey / RGB / palette / with alpha, not interlaced) ->
    (w, h, bytes RGB888). Enough for what the station and the emulator produce."""
    import zlib
    if data[:8] != b"\x89PNG\r\n\x1a\n": raise ValueError(f"not a PNG: {data[:16]!r}")
    pos, idat, palette, head = 8, b"", None, None
    while pos + 8 <= len(data):
        n, kind = struct.unpack_from(">I4s", data, pos)
        body = data[pos + 8:pos + 8 + n]
        if zlib.crc32(kind + body) != struct.unpack_from(">I", data, pos + 8 + n)[0]: raise ValueError(f"PNG chunk {kind!r}: bad CRC")
        if kind == b"IHDR": head = struct.unpack(">IIBBBBB", body)
        elif kind == b"PLTE": palette = body
        elif kind == b"IDAT": idat += body
        elif kind == b"IEND": break
        pos += 12 + n
    w, h, depth, ctype, _, _, interlace = head
    if depth != 8 or interlace != 0 or ctype not in (0, 2, 3, 4, 6): raise ValueError(f"unsupported PNG: {head}")
    bpp = {0: 1, 2: 3, 3: 1, 4: 2, 6: 4}[ctype]
    raw, stride = zlib.decompress(idat), w * bpp
    if len(raw) != h * (stride + 1): raise ValueError(f"PNG data is {len(raw)} bytes, expected {h * (stride + 1)}")
    out, prev = bytearray(), bytearray(stride)
    for y in range(h):
        f, line = raw[y * (stride + 1)], bytearray(raw[y * (stride + 1) + 1:(y + 1) * (stride + 1)])
        if f == 1:
            for i in range(bpp, stride): line[i] = (line[i] + line[i - bpp]) & 255
        elif f == 2:
            for i in range(stride): line[i] = (line[i] + prev[i]) & 255
        elif f == 3:
            for i in range(stride): line[i] = (line[i] + ((line[i - bpp] if i >= bpp else 0) + prev[i]) // 2) & 255
        elif f == 4:
            for i in range(stride):
                a, b, c = (line[i - bpp] if i >= bpp else 0), prev[i], (prev[i - bpp] if i >= bpp else 0)
                p = a + b - c
                pa, pb, pc = abs(p - a), abs(p - b), abs(p - c)
                line[i] = (line[i] + (a if pa <= pb and pa <= pc else b if pb <= pc else c)) & 255
        elif f != 0: raise ValueError(f"PNG filter {f}")
        out += line
        prev = line
    if ctype == 2: rgb = bytes(out)
    elif ctype == 6: rgb = bytes(b for i in range(0, len(out), 4) for b in out[i:i + 3])
    elif ctype == 0: rgb = bytes(b for v in out for b in (v, v, v))
    elif ctype == 4: rgb = bytes(b for v in out[0::2] for b in (v, v, v))
    else: rgb = bytes(b for v in out for b in palette[v * 3:v * 3 + 3])
    return w, h, rgb


_SHR3, _SHR2 = bytes(v >> 3 for v in range(256)), bytes(v >> 2 for v in range(256))


def rgb565_key(rgb):
    """RGB888 bytes reduced to what an RGB565 panel can show (r>>3, g>>2, b>>3), for comparing
    pictures whose 5/6-bit channels were expanded to 8 bits in different ways."""
    return rgb[0::3].translate(_SHR3) + rgb[1::3].translate(_SHR2) + rgb[2::3].translate(_SHR3)


def heap_lines(text):
    """(stage, internal free, internal min, psram free, psram min) of every MEM line in a log."""
    out = []
    for m in re.finditer(r"MEM (\S.*?)\s+internal free\s+(\d+) \(min\s+(\d+)\)\s+psram free\s+(\d+) \(min\s+(\d+)\)", text):
        out.append((m.group(1).strip(), *(int(m.group(i)) for i in range(2, 6))))
    return out


def tone_level(x, rate, hz):
    """Amplitude of the `hz` component of the samples (Goertzel)."""
    import math
    if not x: return 0.0
    c = 2 * math.cos(2 * math.pi * hz / rate)
    s1 = s2 = 0.0
    for v in x: s1, s2 = v + c * s1 - s2, s1
    return math.sqrt(max(s1 * s1 + s2 * s2 - c * s1 * s2, 0.0)) * 2 / len(x)


def noise(seconds, amp=3000, rate=16000, seed=1):
    r = random.Random(seed)
    return [r.randint(-amp, amp) for _ in range(int(seconds * rate))]
