#!/usr/bin/env python3
"""End-to-end tests of stage 3: conversations (bots, chats, dictation, voice calls) and apps
(the bot builds and runs wasm programs, the home-screen app) on the real firmware image in
m5emu, against `tools/fakegrok` (backend, login page, bots, speech recogniser, voice socket) and
`tools/buildsrv` (the build server of the bot's `build` command).

Built on the stage-2 suite (`e2e_cloud.py`): one emulator and one freshly started fakegrok per
test, WiFi from the cached settings partition, the tests one after another. Sound is checked by
measurement with the host simulator's own tools (`hostsim` script commands `make-wav`,
`wav-info`, `wav-find`), holes in a playback are looked for sample by sample here.

Evidence: tests/evidence/s3_<test>/ (numbered screenshots, uart0.log, fakegrok.log, WAV files,
measurements.txt); what the last run printed: tests/evidence/s3_results.txt.
"""
import json, math, os, re, shutil, socket, struct, subprocess, sys, tempfile, threading, time, urllib.request, wave

sys.path.insert(0, os.path.join(os.path.dirname(os.path.abspath(__file__)), "harness"))
import board
import e2e_cloud as cloud
from e2e_cloud import (CACHE, EOL, Frames, Skip, expect, mem_console, mem_text, stack_after)
from station import (EVIDENCE, HOSTSIM, ROOT, Failure, hostsim, plain, png_to_rgb, rgb565_key, tone_level)
from fakegrok import HOST_ADDR, FakeError
from m5emu_harness import bmp_to_rgb, png_from_rgb

IMAGE = cloud.CLOUD_IMAGE
BUILDSRV = os.environ.get("BUILDSRV", os.path.join(ROOT, ".target/host/release/buildsrv"))
BUILDSRV_PORT = int(os.environ.get("BUILDSRV_PORT", "18175"))
SEED = os.path.join(ROOT, "tools/hostsim/scripts/chat_seed.json")
EXAMPLES = os.path.join(ROOT, "sdk/examples")
PORT_BASE = int(os.environ.get("STAGE3_PORT_BASE", "18120"))   # (another run side by side: other ports)
PSRAM_TOTAL = cloud.PSRAM_TOTAL

TESTS = []


def test(fn):
    TESTS.append(fn)
    return fn


def image_time(path):
    return time.strftime("%Y-%m-%d %H:%M:%S", time.localtime(os.path.getmtime(path)))


# ------------------------------------------------------------------------------------------
# Sound: the simulator's tools, and a look at a playback sample by sample

def wavtool(*lines):
    """Run script commands of the host simulator (`make-wav`, `wav-info`, `wav-find`: the code
    the simulator's own scripts measure with) -> the result text of each command, in order."""
    with tempfile.TemporaryDirectory() as d:
        script = os.path.join(d, "wav.txt")
        with open(script, "w") as f: f.write("\n".join(lines) + "\nquit\n")
        p = hostsim("run", "--script", script, "--out", d, "--log")
    text = p.stdout + p.stderr
    out = dict((int(n), v) for n, v in re.findall(r"^\[script:(\d+)\] = (.*)$", text, re.M))
    if p.returncode != 0:
        raise Failure(f"hostsim's sound tools failed on {lines}: {text[-600:]}")
    return [out.get(i + 1, "") for i in range(len(lines))]


def make_wav(path, rate, *segments):
    """`make-wav`: silence:MS, tone:HZ:MS[:AMP], beeps:HZ:MS[:ON:OFF[:AMP]], voice:MS[:SEED]."""
    wavtool(f'make-wav "{path}" {rate} ' + " ".join(segments))
    return path


def wav_info(path):
    """-> {rate, ms, sound_ms, rms, peak, hz} (the sound: first to last sample that is not silence)."""
    text = wavtool(f'wav-info "{path}"')[0]
    return {k: float(v) for k, v in re.findall(r"(\w+)=([-\d.]+)", text)}


def wav_find(hay, needle, ms=None):
    """Where the sound of `needle` (silence at its ends cut off; its first `ms` only) is in
    `hay`, both taken at 16 kHz: -> (normalised correlation, position in ms)."""
    text = wavtool(f'wav-find "{hay}" "{needle}"' + (f" {ms}" if ms else ""))[0]
    m = re.search(r"corr=([-\d.]+) at_ms=(\d+)", text)
    if not m: raise Failure(f"wav-find {hay} {needle}: {text!r}")
    return float(m.group(1)), int(m.group(2))


def read_wav(path):
    """-> (samples of the first channel, rate)."""
    with wave.open(path, "rb") as w:
        rate, ch, n = w.getframerate(), w.getnchannels(), w.getnframes()
        if w.getsampwidth() != 2: raise Failure(f"{path}: not 16-bit PCM")
        s = struct.unpack(f"<{n * ch}h", w.readframes(n))
    return list(s[::ch]), rate


def write_wav(path, samples, rate):
    with wave.open(path, "wb") as w:
        w.setnchannels(1); w.setsampwidth(2); w.setframerate(rate)
        w.writeframes(struct.pack(f"<{len(samples)}h", *samples))
    return path


def runs_of_sound(samples, rate, quiet=300, window_ms=1.0):
    """The sound as alternating runs: [(is_sound, start_ms, length_ms), …] from the first to
    the last sample that is not silence. A window of `window_ms` counts as silent when no
    sample in it reaches `quiet` (a tone of a few hundred hertz at a few thousand units has a
    peak in every millisecond, so a hole of two milliseconds is seen)."""
    n = max(1, int(rate * window_ms / 1000))
    loud = [max(abs(v) for v in samples[i:i + n]) >= quiet for i in range(0, len(samples) - n + 1, n)]
    if True not in loud: return []
    first, last = loud.index(True), len(loud) - 1 - loud[::-1].index(True)
    out, start = [], first
    for i in range(first + 1, last + 2):
        if i == last + 1 or loud[i] != loud[start]:
            out.append((loud[start], (start - first) * window_ms, (i - start) * window_ms))
            start = i
    return out


def beeps_report(samples, rate, on_ms=160, off_ms=90):
    """A playback of fakegrok's bot voice (beeps `on_ms` on, `off_ms` off) -> (bursts, holes,
    text): the number of bursts, and every place where the pattern is broken: a silence inside
    a burst or a pause of another length — [(at_ms from the start of the sound, length_ms,
    what)]."""
    runs = runs_of_sound(samples, rate)
    bursts = sum(1 for r in runs if r[0])
    odd = []
    for i, (sound, at, length) in enumerate(runs):
        last = i == len(runs) - 1
        if sound and abs(length - on_ms) > 3 and not (last and length < on_ms):
            odd.append((at, length, f"a burst of {length:.0f} ms"))
        if not sound and abs(length - off_ms) > 3:
            odd.append((at, length, f"a silence of {length:.0f} ms"))
    return bursts, odd, runs


def level_rms(samples):
    return math.sqrt(sum(v * v for v in samples) / len(samples)) if samples else 0.0


# ------------------------------------------------------------------------------------------
# The picture

def ink(png_path, x, y, w, h):
    """How many pixels of a rectangle of a screenshot are not its background (its most common
    colour): a mark without text, such as the unread dot at the end of a list row."""
    with open(png_path, "rb") as f: W, H, rgb = png_to_rgb(f.read())
    x, y = max(0, x), max(0, y)
    x1, y1 = min(W, x + w), min(H, y + h)
    count = {}
    for yy in range(y, y1):
        row = rgb[(yy * W + x) * 3:(yy * W + x1) * 3]
        for i in range(0, len(row), 3):
            c = row[i:i + 3]
            count[c] = count.get(c, 0) + 1
    return (x1 - x) * (y1 - y) - max(count.values()) if count else 0


def brightest(png_path, rect):
    """The brightest pixel (sum of r, g, b) in a rectangle (x, y, w, h) of a screenshot: tells
    dimmed text from normal text."""
    with open(png_path, "rb") as f: W, H, rgb = png_to_rgb(f.read())
    x, y, w, h = rect
    best = 0
    for yy in range(max(0, y), min(H, y + h)):
        row = rgb[(yy * W + max(0, x)) * 3:(yy * W + min(W, x + w)) * 3]
        best = max(best, max(row[i] + row[i + 1] + row[i + 2] for i in range(0, len(row), 3)))
    return best


# ------------------------------------------------------------------------------------------
# One station, its backend, and what stage 3 adds

# a round glass's buttons are pictures on its lower arc (ui/round's `arc_buttons`): the place of
# each and how many there are
ARC = {"Chats": (0, 3), "Dictate": (0, 2), "Call": (1, 2), "Mute": (0, 2), "Hang up": (1, 2)}

class Lab(cloud.Lab):
    """The stage-2 lab (a fresh fakegrok + one emulated station with WiFi) with the evidence in
    s3_<name>, optionally another image, and the helpers of the conversation and app tests."""
    def __init__(self, name, port, image=None, settings=(), fake_http_port=None, prefix="s3_"):
        # (the callers of these tests take their time before they speak: the bot does not greet
        # a silent caller meanwhile, unless a test sets the grace period itself)
        if not any(str(s).startswith("voice_first_grace_ms=") for s in settings):
            settings = tuple(settings) + ("voice_first_grace_ms=60000",)
        super().__init__(name, port, settings=settings, prefix=prefix, image=image or IMAGE, fake_http_port=fake_http_port)
        self.note("measurements.txt", f"image {self.image} built {image_time(self.image)}")
        self.psram_low = None

    # ---------------------------------------------------------------- chats
    def seed_chats(self):
        """Three bots (the simulator's chat_seed.json), put there before the station connects:
        Grok (main), House, Research (wrote ten minutes ago, three unread messages)."""
        now = int(time.time())
        with open(SEED) as f: text = f.read()
        text = text.replace("@JUST_NOW@", f"{now - 600}000").replace("@DAY_AGO@", f"{now - 86400}000")
        out = self.fake.post("chats/seed", json.loads(text))
        expect(out.get("seeded") == 3, f"chats/seed: {out}")

    def unread(self, agent):
        for a in self.fake.get("chats/agents"):
            if a.get("agent_id") == agent: return a.get("unread_count")
        raise Failure(f"[{self.name}] no bot {agent} on the backend")

    def press(self, label):
        """Tap the button that says `label`, or its picture on a round glass."""
        if not board.ROUND: return self.rig.tap_text(label)
        (w, h), (i, n) = board.PIXELS, ARC[label]
        r = min(w, h) // 2
        k = lambda v: v * r // 120
        self.rig.settle(5)
        self.rig.emu.tap(w // 2 - (n * k(40) + (n - 1) * k(10)) // 2 + k(40) // 2 + i * (k(40) + k(10)), h // 2 + r * 70 // 100)

    def open_bots(self):
        """Home -> the bots list: a tap on the clock face (the Core2: its A, B, C are below the
        screen), else on the dock's Chats."""
        mark = self.rig.mark()
        if board.ID.startswith("core2"):
            self.rig.emu.tap(160, 100)
        else:
            self.press("Chats")
        self.wait(r"ui: route Bots", mark, timeout=60)

    def open_chat(self, bot="Research", row="Found 4 sources"):
        """Home -> bots -> the chat of `bot` with its transcript on the glass."""
        rig = self.rig
        self.open_bots()
        rig.wait_text(bot, timeout=60)
        rig.settle(5)
        mark = rig.mark()
        rig.tap_text(bot)
        self.wait(r"ui: route Chat", mark, timeout=60)
        rig.wait_text(row, timeout=60)
        if not board.ROUND: rig.wait_text("Dictate", timeout=30)
        rig.settle(5)

    def wait_emu(self, pattern, since, seconds):
        """Wait for a log line for at most `seconds` of *emulated* time: -> the match or None."""
        rx = re.compile(pattern.encode())
        end = self.emu_s() + seconds
        while True:
            m = rx.search(self.rig.emu.uart, since)
            if m or self.emu_s() >= end: return m
            time.sleep(0.05)

    # ---------------------------------------------------------------- numbers
    def mem(self, label, file="measurements.txt"):
        """The console's `mem`, written down: -> (internal free, min, psram free, min)."""
        h = mem_console(self.rig)
        self.note(file, f"MEM {label:44} {mem_text(h)}")
        return h

    def cpu(self, label, seconds=10.0, file="measurements.txt"):
        """Instructions the emulator executed per emulated second over a window (both cores
        together: the emulator's counter is one number; a core that waits for an interrupt
        executes nothing) -> instructions per emulated second."""
        emu = self.rig.emu
        a = emu.get_state()
        end = time.time() + max(120, seconds * 30)
        while True:
            time.sleep(0.05)
            b = emu.get_state()
            if b["time"] - a["time"] >= seconds: break
            if time.time() > end: raise Failure(f"[{self.name}] emulated time does not advance ({label})")
        dt, di = b["time"] - a["time"], b["insns"] - a["insns"]
        rate = di / dt
        self.note(file, f"CPU {label:44} {rate / 1e6:8.3f} M instructions per emulated s "
                        f"({di} in {dt:.2f} s, emulator speed {b.get('speed')})")
        return rate

    def lowest_psram(self):
        """The lowest `psram free (min)` any MEM line of this test's log reported."""
        lows = [int(v) for v in re.findall(r"psram free\s+\d+ \(min\s+(\d+)\)", self.rig.log_plain())]
        return min(lows) if lows else None

    def finish(self, panics=0):
        low = self.lowest_psram()
        if low is not None:
            self.note("measurements.txt", f"lowest PSRAM free (min) in this test: {low} B = {PSRAM_TOTAL - low} B in use at the worst moment")
        return super().finish(panics)


class BuildSrv:
    """`buildsrv serve` on the address compiled into the image (STATION_BUILD_URL)."""
    def __init__(self, log_dir, port=BUILDSRV_PORT):
        self.url = f"http://{HOST_ADDR}:{port}"
        if not os.path.exists(BUILDSRV):
            raise Skip(f"{BUILDSRV} is missing: build tools/buildsrv (tests/run.sh stage3 does)")
        s = socket.socket()
        try:
            s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
            s.bind(("0.0.0.0", port))
        except OSError:
            raise Failure(f"port {port} is in use: another buildsrv (or stage-3 run) is active") from None
        finally:
            s.close()
        cache = os.path.join(CACHE, "buildsrv")
        os.makedirs(cache, exist_ok=True)
        self.log_path = os.path.join(log_dir, "buildsrv.log")
        self.log_file = open(self.log_path, "wb")
        env = dict(os.environ)
        self.proc = subprocess.Popen([BUILDSRV, "serve", "--listen", f"0.0.0.0:{port}", "--cache", cache],
                                     stdout=self.log_file, stderr=subprocess.STDOUT, stdin=subprocess.DEVNULL, env=env)
        end = time.time() + 300          # the first start compiles the SDK
        while True:
            if self.proc.poll() is not None:
                raise Failure(f"buildsrv exited at start: {open(self.log_path).read()[-600:]}")
            try:
                self.health = json.loads(urllib.request.urlopen(f"http://127.0.0.1:{port}/health", timeout=5).read())
                break
            except (OSError, ValueError):
                if time.time() > end:
                    self.close()
                    raise Failure("buildsrv did not start listening within 300 s") from None
                time.sleep(0.2)

    def close(self):
        if self.proc.poll() is None:
            self.proc.terminate()
            try: self.proc.wait(5)
            except subprocess.TimeoutExpired: self.proc.kill()
        self.log_file.close()

    def __enter__(self): return self
    def __exit__(self, *a): self.close()


# ------------------------------------------------------------------------------------------ (A1)
def row_y(rig, text, shot):
    hits = rig.find_text(text, shot)
    if not hits: raise Failure(f"[{rig.name}] {text!r} is not on the screen ({shot})")
    return hits[0][1]


def has_unread_dot(rig, name, shot):
    """The unread mark: a dot at the right end of the bot's row."""
    return ink(shot, 290, row_y(rig, name, shot), 28, 30) > 20


@test
def test_a1_bots_and_chat(port):
    """Seeded chats -> Home shows the unread count -> the bots list (order, unread mark, a bot
    that writes while the list shows) -> a chat (transcript, marked read, a live message) ->
    back to the list and home."""
    with Lab("a1_bots_chat", port) as lab:
        rig, fake = lab.rig, lab.fake
        lab.seed_chats()
        lab.boot_signed_in()
        idle = lab.mem("home, signed in and connected")

        # home knows about the unread messages
        rig.wait_text("New messages: 3", timeout=120)
        rig.settle(5)
        rig.shot("home_unread")
        mark = rig.mark()
        rig.tap_text("New messages: 3")
        lab.wait(r"ui: route Bots", mark, timeout=60)
        for text in ("Research", "Found 4 sources", "Hello from Grok", "The hall light is off"):
            rig.wait_text(text, timeout=60)
        rig.settle(5)
        bots = rig.shot("bots")
        # the order: Grok (main), Research (wrote ten minutes ago), House
        ys = [row_y(rig, name, bots) for name in ("Hello from Grok", "Research", "House")]
        expect(ys[0] < ys[1] < ys[2], f"the bots are not in the order Grok, Research, House: rows at y = {ys} ({bots})")
        expect(has_unread_dot(rig, "Research", bots), f"Research's row has no unread mark ({bots})")
        expect(not has_unread_dot(rig, "House", bots), f"House's row has an unread mark ({bots})")
        lab.mem("bots list")
        # a bot writes while the list is on the screen: its preview changes, its row gets the mark
        fake.ctl("say", "bot_home", "The door is open", check=True)
        rig.wait_text("The door is open", timeout=60)
        rig.settle(5)
        bots2 = rig.shot("bots_house_wrote")
        expect(not rig.find_text("The hall light is off", bots2), f"the old preview is still there ({bots2})")
        expect(has_unread_dot(rig, "House", bots2), f"House's row has no unread mark after its message ({bots2})")

        # open Research: its transcript; the chat is marked read on the server
        expect(lab.unread("bot_research") == 3, f"unread_count of bot_research before the chat is opened: {lab.unread('bot_research')}")
        mark = rig.mark()
        rig.tap_text("Research")
        lab.wait(r"ui: route Chat", mark, timeout=60)
        rig.wait_text("Found 4 sources", timeout=60)
        rig.settle(5)
        chat = rig.shot("chat")
        for text in ("Find audio notes", "Looking into it", "Found 4 sources", "Dictate", "Call"):
            expect(rig.find_text(text, chat), f"{text!r} is not on the chat screen ({chat})")
        ys = [row_y(rig, t, chat) for t in ("Find audio notes", "Looking into it", "Found 4 sources")]
        expect(ys[0] < ys[1] < ys[2], f"the transcript rows are out of order: y = {ys} ({chat})")
        lab.poll("the backend to see the chat read", lambda: lab.unread("bot_research") == 0, timeout=60)
        lab.mem("chat open")
        # the bot writes on its own: the row appears
        fake.ctl("say", "bot_research", "One more thing: see the wiki", check=True)
        rig.wait_text("One more thing: see the wiki", timeout=60)
        rig.settle(5)
        live = rig.shot("chat_live_message")
        expect(row_y(rig, "One more thing", live) > row_y(rig, "Found 4 sources", live), f"the live message is not below the transcript ({live})")
        # it counts as read once it has been on the screen for a second and a half
        rig.emu.sleep_emu(3.0)
        lab.poll("the live message to be marked read", lambda: lab.unread("bot_research") == 0, timeout=60)

        # back (key A): the list, then home; only House's message is unread now
        mark = rig.mark()
        rig.key("A")
        lab.wait(r"ui: route Bots", mark, timeout=60)
        rig.wait_text("The door is open", timeout=60)
        rig.settle(5)
        back = rig.shot("bots_again")
        expect(not has_unread_dot(rig, "Research", back), f"Research still has the unread mark after its chat was read ({back})")
        expect(has_unread_dot(rig, "House", back), f"House lost its unread mark ({back})")
        mark = rig.mark()
        rig.key("A")
        lab.wait(r"ui: route Home", mark, timeout=60)
        rig.wait_text("New messages: 1", timeout=60)
        rig.settle(5)
        rig.shot("home_one_unread")
        after = lab.mem("home again")
        expect(abs(after[0] - idle[0]) < 12_000, f"internal heap before and after the chats: {idle[0]} -> {after[0]}")
        lab.finish()


# ------------------------------------------------------------------------------------------ (A2)
def last_recording(lab, source, path):
    """The newest recording fakegrok kept from `source` (`transcribe_audio`, `voice_call`), saved as
    a WAV file -> its record."""
    recs = [r for r in lab.fake.get("audio") if r.get("source") == source]
    expect(recs, f"fakegrok has no {source} recording")
    rec = recs[-1]
    data = lab.fake.get(f"audio/{rec['id']}.wav", raw=True, timeout=60)
    with open(path, "wb") as f: f.write(data)
    return rec


@test
def test_a2_dictation_and_reply(port):
    """Dictation from the chat: a sentence into the emulated microphone, the recogniser's text
    as the result (the recogniser's recording is compared with what was played), Send: the
    pending bubble, the message on the server, the bot's reply growing on the glass."""
    with Lab("a2_dictation", port) as lab:
        rig, fake = lab.rig, lab.fake
        lab.seed_chats()
        lab.boot_signed_in()
        lab.open_chat()
        before = lab.mem("chat open, before dictation")

        # the sentence: silence, 1.3 s of a speech-like sound, silence; the end of speech stops
        # the recording (1.2 s of silence), the recogniser's answer is the result
        said = make_wav(os.path.join(lab.dir, "said.wav"), 16000, "silence:300", "voice:1300:7", "silence:300")
        want = wav_info(said)
        result = None
        for attempt in (1, 2, 3):
            fake.ctl("stt-script", "Water the plants", check=True)
            mark = rig.mark()
            rig.tap_text("Dictate" if attempt == 1 else "Redo")
            lab.wait(r"audio: recording at 16000 Hz", mark, timeout=60)
            rig.wait_text("Speak", timeout=30)
            if attempt == 1:
                expect(rig.sees("Done"), "the dictation sheet has no Done button")
                rig.shot("dictating")
                during = lab.mem("dictating (recording)")
            # the connection for the upload is opened as the recording starts; while the emulator
            # is behind real time with that (a TLS handshake) its microphone drops samples: the
            # sentence is spoken when the connection is there and the device has run on a little
            lab.wait(r"dictation: connected ahead", mark, timeout=60)
            rig.emu.sleep_emu(0.5)
            rig.play(said)
            rig.wait_text("Water the plants", timeout=120)
            rig.wait_text("Send", timeout=30)
            rig.settle(5)
            heard = os.path.join(lab.dir, f"heard_stt_{attempt}.wav")
            rec = last_recording(lab, "transcribe_audio", heard)
            expect(rec.get("transcript") == "Water the plants", f"the recogniser's record: {rec}")
            got = wav_info(heard)
            corr, at = wav_find(heard, said)
            line = (f"dictation attempt {attempt}: played {want['sound_ms']:.0f} ms of voice (rms {want['rms']:.0f}); the recogniser got "
                    f"{got['ms']:.0f} ms at {got['rate']:.0f} Hz with {got['sound_ms']:.0f} ms of sound (rms {got['rms']:.0f}), "
                    f"correlation with the played clip {corr:.3f} at {at} ms")
            lab.note("measurements.txt", line)
            # an emulator that fell behind drops microphone samples: the recording is too short
            if got["rate"] == 16000 and abs(got["sound_ms"] - want["sound_ms"]) <= 50 and corr >= 0.90:
                result = (attempt, got, corr)
                break
            print(f"[{lab.name}] {line}: playing it again (Redo)", flush=True)
        expect(result, "the recogniser never got the whole sentence in three attempts (see measurements.txt)")
        shot = rig.shot("dictation_result")
        for text in ("Water the plants", "Send", "Redo"):
            expect(rig.find_text(text, shot), f"{text!r} is not on the result sheet ({shot})")
        # it went as one unary request (a WAV body over HTTP/1.1)
        stt = fake.log("TranscribeAudio")
        expect(stt and all(r.get("http_version") == "HTTP/1.1" and r.get("status") == 200 for r in stt), f"TranscribeAudio requests: {stt}")

        # Send: the bubble is there at once, while the message is still on its way (the server
        # takes a while to accept this one) ...
        # (a reply comes in steps slow enough to be seen growing: wall-clock steps of the fake)
        fake.ctl("config", "reply_chunk_delay_ms=1500", check=True)
        fake.post("chats/script", {"agent_id": "bot_research", "text": "Noted.\n\nFriday at nine.\n\nThat is all.",
                                   "preview_steps": 6, "delay_ms": 500})
        fake.ctl("fault", json.dumps({"target": "SendGrokBotUserMessage", "times": 1, "delay_ms": 6000, "action": "pass"}), check=True)
        mark = rig.mark()
        rig.tap_text("Send")
        rig.wait_no_text("Redo", timeout=30)
        hit = rig.wait_text("Water the plants", timeout=30)[0]
        pending = rig.shot("pending_bubble")
        pending_light = brightest(pending, rig.find_text("Water the plants", pending)[0])
        caught = not any(m.get("text") == "Water the plants" for m in fake.get("chats/sent"))
        # ... then the server has it, word for word, from this station
        machine = fake.computer()["machine_id"] if "machine_id" in fake.computer() else fake.wait_online()
        sent = lab.poll("the message to reach the server", lambda: [m for m in fake.get("chats/sent?wait_ms=5000", timeout=30)
                                                                   if m.get("text") == "Water the plants"], timeout=120)
        expect(len(sent) == 1, f"the message arrived {len(sent)} times: {sent}")
        expect(machine in json.dumps(sent[0]), f"the sent message does not name this station ({machine}): {sent[0]}")
        # ... and the bot's reply grows on the glass
        rig.wait_text("Noted.", timeout=120)
        growing = rig.shot("reply_growing")
        grew = not rig.find_text("That is all.", growing)
        rig.wait_text("Friday at nine.", timeout=120)
        rig.wait_text("That is all.", timeout=120)
        rig.settle(5)
        done = rig.shot("reply_complete")
        expect(grew, f"the reply did not grow: its end was there with its beginning ({growing})")
        expect(rig.find_text("Water the plants", done), f"the sent message is not in the transcript ({done})")
        final_light = brightest(done, rig.find_text("Water the plants", done)[0])
        if caught:
            lab.note("measurements.txt", f"pending bubble on the glass while the server had not accepted the message yet: its text is dimmed "
                                         f"(brightest pixel {pending_light}), the echoed message is not ({final_light})")
            expect(pending_light < final_light - 30, f"the pending bubble does not look pending: brightest pixel {pending_light} against {final_light} "
                                                     f"once echoed ({pending}, {done})")
        else:
            lab.note("measurements.txt", "the pending bubble could not be caught before the server had the message (slow host)")
        expect(row_y(rig, "Water the plants", done) < row_y(rig, "Noted.", done), f"the reply is not below the message ({done})")
        p = fake.ctl("transcript", "bot_research", check=True)
        expect("Water the plants" in p.stdout and "That is all." in p.stdout, f"the server's transcript: {p.stdout[-600:]}")
        after = lab.mem("after dictation, send and reply")
        lab.note("measurements.txt", f"dictation attempts needed: {result[0]}")
        expect(abs(after[0] - before[0]) < 12_000, f"internal heap before and after: {before[0]} -> {after[0]}")
        lab.finish()


# ------------------------------------------------------------------------------------------ (A3)
def beeps_wav(lab, ms):
    """What fakegrok's bot says for `ms` milliseconds: 880 Hz beeps, 160 ms on, 90 ms off."""
    return make_wav(os.path.join(lab.dir, f"beeps_{ms}.wav"), 24000, f"beeps:880:{ms}:160:90:9000")


def played_out(lab, quiet_ms=300, timeout=30):
    """What the emulated speaker played since the last capture, up to the moment it has been
    quiet for `quiet_ms` of emulated time (longer than the beeps' pauses): -> (samples, rate).
    On a full-duplex board the call is back to listening once the station has handed the answer
    to the audio task; its last few hundred milliseconds are then still in the codec's rings,
    on their way to the speaker."""
    rig, pcm, rate = lab.rig, [], 0
    heard = None                                    # emulated time of the last sound seen
    end = time.time() + timeout
    while True:
        now = rig.emu.emu_time()
        chunk, r = rig.speaker_capture()
        if chunk:
            pcm += chunk
            rate = r
            if any(abs(v) >= 300 for v in chunk): heard = now
        if heard is not None and now - heard >= quiet_ms / 1000:
            return pcm, rate
        if time.time() > end:
            raise Failure(f"[{lab.name}] the emulated speaker did not fall quiet within {timeout} s")
        rig.emu.sleep_emu(0.05)


def playback(lab, label, reply_ms, whole=True, played=None):
    """What the emulated speaker played since the last capture (or `played`: (samples, rate)),
    measured: saved as LABEL.wav; -> a dict (rate, sound_ms, hz, rms of the bursts, correlation
    of the reply's first second and of the whole reply with the reference beeps, the breaks in
    the beep pattern)."""
    pcm, rate = played or lab.rig.speaker_capture()
    expect(pcm and rate, f"[{lab.name}] the emulated speaker played nothing ({label})")
    path = write_wav(os.path.join(lab.dir, f"{label}.wav"), pcm, rate)
    info = wav_info(path)
    ref = beeps_wav(lab, reply_ms)
    first, _ = wav_find(path, ref, 1000)
    try: corr, _ = wav_find(path, ref) if whole else (None, 0)
    except Failure: corr = 0.0                       # shorter than the reference
    bursts, odd, runs = beeps_report(pcm, rate)
    start = next((i for i, v in enumerate(pcm) if abs(v) >= 300), 0)
    loud = [v for (s, at, n) in runs if s for v in pcm[start + int(at * rate / 1000):start + int((at + n) * rate / 1000)]]
    out = {"rate": rate, "ms": info["ms"], "sound_ms": info["sound_ms"], "hz": info["hz"], "peak": info["peak"],
           "burst_rms": level_rms(loud), "first_second": first, "corr": corr, "bursts": bursts, "odd": odd, "path": path}
    lab.note("measurements.txt",
             f"SPEAKER {label}: emulator reports {rate} Hz; {info['ms']:.0f} ms captured, sound {info['sound_ms']:.0f} ms (reply {reply_ms} ms), "
             f"strongest frequency {info['hz']:.1f} Hz, peak {info['peak']:.0f}, rms of the beeps {out['burst_rms']:.0f}; correlation with the "
             f"reference beeps: first second {first:.3f}" + (f", whole reply {corr:.3f}" if corr is not None else "") + f"; {bursts} bursts")
    for at, length, what in odd:
        lab.note("measurements.txt", f"SPEAKER {label}:     pattern broken {at:.0f} ms into the sound: {what} (expected 160 ms on / 90 ms off)")
    if not odd:
        lab.note("measurements.txt", f"SPEAKER {label}:     no hole: every burst 160 ms, every pause 90 ms (1 ms resolution)")
    return out


def start_call(lab):
    """Chat -> Call: the call screen, listening."""
    rig = lab.rig
    mark = rig.mark()
    rig.tap_text("Call")
    lab.wait(r"ui: route Call", mark, timeout=60)
    lab.wait(r"chat: call began", mark, timeout=120)
    lab.wait(r"audio: recording at 16000 Hz", mark, timeout=120)
    rig.wait_text("Listening", timeout=120)
    return mark


def ask(lab, clip, tries=3):
    """The user's turn: play the question until the bot answers (the emulated microphone can
    lose samples on a busy host; then the server hears no speech). -> (log mark before the
    question, number of plays)."""
    rig = lab.rig
    for attempt in range(1, tries + 1):
        mark = rig.mark()
        rig.play(clip)
        try:
            lab.wait(r"audio: playing at \d+ Hz", mark, timeout=40)
            return mark, attempt
        except Failure:
            print(f"[{lab.name}] the bot did not answer the question (attempt {attempt}), asking again", flush=True)
    raise Failure(f"[{lab.name}] the bot did not take the turn after {tries} questions")


def hang_up(lab):
    rig = lab.rig
    mark = rig.mark()
    lab.press("Hang up")
    lab.wait(r"chat: call ended", mark, timeout=120)
    lab.wait(r"ui: route Chat", mark, timeout=60)
    return mark


def interrupted_turn(lab, clip, label, wav, shot, shell=False, arriving=False):
    """A turn with a 9 s answer that the user cuts with a tap about 1.5 s in. Checks what was
    played against what the voice socket was told; the microphone must be back within 2
    emulated seconds (a finding otherwise). -> True if the call is deaf afterwards."""
    rig, fake = lab.rig, lab.fake
    call = fake.get("voice/calls")[0]
    out_before, cuts_before = call["audio_out_ms"], len(call.get("truncations", []))
    fake.ctl("voice-script", json.dumps({"user_transcript": "And tomorrow?", "reply_transcript": "Tomorrow it rains all day long.", "reply_ms": 9000}), check=True)
    rig.speaker_capture()
    mark, plays = ask(lab, clip)
    rig.wait_text("Bot is speaking", timeout=60)
    expect(rig.sees("Tap to interrupt"), "the call screen does not offer 'Tap to interrupt' while the bot speaks")
    # (an answer starts to play when a second of it is there — the call's start reserve; one
    # that arrives at a third of its pace needs 3.3 s for that)
    rig.emu.sleep_emu(5.0 if arriving else 1.5)
    rig.shot(shot)
    if shell:
        t0 = lab.emu_s()
        code, out, err = fake.exec("echo hi", approve=True)
        expect((code, out) == (0, "hi\n"), f"`echo hi` while the bot speaks: exit {code}, {out!r}, {err!r}")
        lab.note("measurements.txt", f"while the bot speaks: `echo hi` served in {lab.emu_s() - t0:.2f} emulated s")
    sent_ms = fake.get("voice/calls")[0]["audio_out_ms"] - out_before
    imark = rig.mark()
    t_tap = lab.emu_s()
    rig.emu.tap(160, 90)                                  # anywhere above the buttons
    back = lab.wait_emu(r"audio: recording at 16000 Hz", imark, 15.0)
    waited = lab.emu_s() - t_tap
    rig.wait_text("Listening", timeout=60)
    rig.shot(shot + "_interrupted")
    played = playback(lab, wav, 9000, whole=False)
    cut = [t.get("audio_end_ms") for t in fake.get("voice/calls")[0].get("truncations", [])][cuts_before:]
    pcm, rate = read_wav(played["path"])
    end = max(i for i, v in enumerate(pcm) if abs(v) >= 300)
    last_ms = max(abs(v) for v in pcm[max(0, end - rate // 1000):end + 1])
    lab.note("measurements.txt", f"{label}: the cut itself: the last sample that sounds is {pcm[end]} (peak of the beeps {played['peak']:.0f}), the last millisecond peaks at "
                                 f"{last_ms}, {len(pcm) - 1 - end} samples of silence follow in the capture: " +
                                 ("the answer is cut at full level, a step to silence (a click on a real speaker)" if last_ms > 0.5 * played["peak"] and abs(pcm[end]) > 0.2 * played["peak"]
                                  else "it ends near zero or faded"))
    lab.note("measurements.txt", f"{label}: question played {plays} time(s); the fake had sent {sent_ms} of 9000 ms when the tap came; the speaker played "
                                 f"{played['sound_ms']:.0f} ms; conversation.item.truncate audio_end_ms {cut}; microphone back "
                                 + (f"{waited:.2f} emulated s after the tap" if back else f"NOT within {waited:.1f} emulated s"))
    expect(played["sound_ms"] < 8000, f"{label}: the tap did not cut the 9 s answer short: the speaker played {played['sound_ms']:.0f} ms")
    if arriving:
        # the answer came slower than it is played: the playback has pauses of its own, and what
        # was played is at most what had arrived
        arrived = fake.get("voice/calls")[0]["audio_out_ms"] - out_before
        expect(len(cut) == 1 and 0 < cut[0] <= arrived + 100,
               f"{label}: the truncation the voice socket was told ({cut} ms) is not within what it had sent ({arrived} ms)")
    else:
        expect(len(cut) == 1 and abs(cut[0] - played["sound_ms"]) < 600,
               f"{label}: the truncation the voice socket was told ({cut} ms) does not match what was played ({played['sound_ms']:.0f} ms)")
    deaf = False
    if not back:
        # the turn is shown as the user's: does the call hear anything?
        before = fake.get("voice/calls")[0]["audio_in_ms"]
        rig.emu.sleep_emu(3.0)
        after = fake.get("voice/calls")[0]["audio_in_ms"]
        deaf = after == before
        lab.finding(f"{label}: after 'tap to interrupt' ({played['sound_ms']:.0f} ms into a 9 s answer of which the station had received {sent_ms} ms) the screen "
                    f"says Listening but the microphone was not opened again within {waited:.0f} emulated s (no `audio: recording` line); uplink in 3 more "
                    f"seconds: {after - before} ms; amplifier output {rig.emu.get_state()['board']['outputs']['speaker']}")
    elif waited > 2.0:
        lab.finding(f"{label}: after 'tap to interrupt' the microphone came back only {waited:.2f} emulated s after the tap")
    return deaf


def handed_on(lab, clip):
    """A turn that hands work on (`send_task`) on a strict service: the receipt is spoken at
    once, the bot's answer appears in its chat seconds later (a `send-message` to the call's
    channel), the station reads it during the call and passes it in as news, the service speaks
    it. The heaps while the chat is read for the answer."""
    rig, fake = lab.rig, lab.fake
    fake.ctl("config", "voice_strict_tools=true", check=True)
    # the longest request there is (2000 characters), in Russian, every character a \uXXXX: 12 kB
    # of arguments through the reader on the second core
    request = ("Узнай цену биткоина и напиши \"коротко\" о том, почему она менялась.\n" * 40)[:2000].strip()
    fake.ctl("voice-script", json.dumps({"user_transcript": "Find the price of bitcoin.", "tool_name": "send_task",
                                         "tool_arguments": json.dumps({"request": request})}), check=True)
    fake.ctl("voice-script", json.dumps({"reply_transcript": "On it.", "reply_ms": 1000}), check=True)
    answer = "Bitcoin is up today."
    fake.post("voice/task", {"outcome_ms": 6000, "outcome": answer})
    before = lab.mem("call: before work is handed on")
    mark, _ = ask(lab, clip)
    rig.wait_text("On it.", timeout=120)
    during = lab.mem("call: work handed on, the chat read for its answer")
    end = time.time() + 300
    while not fake.get("voice/async-updates"):
        if time.time() > end: raise Failure(f"[{lab.name}] the bot's answer did not come back into the call")
        time.sleep(0.5)
    rig.wait_text(answer, timeout=120)
    lab.wait(r"audio: recording at 16000 Hz", mark, timeout=120)
    rig.wait_text("Listening", timeout=60)
    after = lab.mem("call: the answer spoken")
    lab.note("measurements.txt", f"HANDED ON: internal free {before[0]} -> {during[0]} (reading the chat) -> {after[0]}; "
                                 f"internal low-water {before[1]} -> {after[1]}; psram free {before[2]} -> {during[2]} -> {after[2]}")
    updates = fake.get("voice/async-updates")
    contents = [u["async_update"]["payload"][0]["message"]["content"] for u in updates]
    expect(contents == [answer], f"the news passed into the call: {contents}")
    call = fake.get("voice/calls")[0]
    receipt = [e for e in call["client_events"] if e.get("type") == "conversation.item.create" and "receipt" in e["item"].get("output", "")]
    expect(len(receipt) == 1, f"the receipt went into the call {len(receipt)} times")
    tools = fake.get("voice/tool-calls")
    expect([t["name"] for t in tools] == ["send_task"] and tools[0]["input"].get("request") == request,
           f"the relay: {[(t['name'], len(t['input'].get('request', ''))) for t in tools]}")
    fake.ctl("config", "voice_strict_tools=false", check=True)


@test
def test_a3_call(port):
    """A voice call in turns: the question reaches the voice socket, the bot's answer leaves
    the emulated speaker (measured), captions, a second turn cut by a tap, hang up, the call's
    row and record; the bot's computer channel works during the call, `tone` is refused."""
    if board.DUPLEX: raise Skip("this board's calls are full duplex (test_a3_call_duplex)")
    with Lab("a3_call", port) as lab:
        rig, fake = lab.rig, lab.fake
        lab.seed_chats()
        lab.boot_signed_in()
        lab.open_chat()
        question = make_wav(os.path.join(lab.dir, "ask.wav"), 16000, "silence:800", "voice:900:3", "silence:600")
        question2 = make_wav(os.path.join(lab.dir, "ask2.wav"), 16000, "silence:500", "voice:1100:5", "silence:600")

        # --- the first turn: three seconds of the bot's voice and a caption
        fake.ctl("voice-script", json.dumps({"user_transcript": "What is the weather?", "reply_transcript": "Sunny, plus five.", "reply_ms": 3000}), check=True)
        rig.speaker_capture()
        start_call(lab)
        rig.settle(5)
        shot = rig.shot("call_listening")
        for text in ("Listening", "Your turn", "Hang up"):
            expect(rig.find_text(text, shot), f"{text!r} is not on the call screen ({shot})")
        expect(re.search(r"audio: recording at 16000 Hz", rig.log_plain()), "the call's microphone does not run at 16 kHz")
        mark, plays = ask(lab, question)
        m = lab.wait(r"audio: playing at (\d+) Hz", mark, timeout=10)
        play_rate = int(m.group(1))
        rig.wait_text("Bot is speaking", timeout=60)
        rig.wait_text("Sunny, plus five.", timeout=60)
        speaking = rig.shot("call_bot_speaking")
        for text in ("Bot is speaking", "Sunny, plus five.", "Hang up"):
            expect(rig.find_text(text, speaking), f"{text!r} is not on the call screen while the bot speaks ({speaking})")
        # the bot has said it; the turn is the user's again
        lab.wait(r"audio: recording at 16000 Hz", mark, timeout=120)
        rig.wait_text("Listening", timeout=60)
        first = playback(lab, "played_turn1", 3000)
        lab.note("measurements.txt", f"turn 1: question played {plays} time(s); the station played at {play_rate} Hz")
        expect(first["rate"] == play_rate, f"the emulator's speaker ran at {first['rate']} Hz, the station opened it at {play_rate} Hz")
        expect(2850 <= first["sound_ms"] <= 3100, f"the speaker played {first['sound_ms']:.0f} ms of sound for a reply of 3000 ms")
        expect(877 <= first["hz"] <= 883, f"the strongest frequency of the playback is {first['hz']:.1f} Hz, not 880")
        expect(first["first_second"] >= 0.9, f"the first second of the playback does not match the bot's beeps (correlation {first['first_second']:.3f})")

        # --- the bot's computer during the call: a shell request is served, `tone` is refused
        t0 = lab.emu_s()
        code, out, err = fake.exec("echo hi", approve=True)
        took = lab.emu_s() - t0
        expect((code, out) == (0, "hi\n"), f"`echo hi` during the call: exit {code}, {out!r}, {err!r}")
        code, out, err = fake.exec("tone 440 100", approve=True)
        expect(code != 0 and "busy" in err, f"`tone` during the call should be refused as busy: exit {code}, {out!r}, {err!r}")
        lab.note("measurements.txt", f"during the call: `echo hi` served in {took:.2f} emulated s; `tone 440 100` -> exit {code}: {err.strip()}")
        rig.wait_text("Listening", timeout=60)

        # --- the second turn: a long answer, cut by a tap. fakegrok sends an answer at four
        # times real time, so all of it has arrived when the tap comes ...
        deaf = interrupted_turn(lab, question2, "turn 2", "played_turn2_interrupted", "call_second_turn", shell=True)
        turns = 2
        if not deaf:
            # a third turn after the interruption
            fake.ctl("voice-script", json.dumps({"user_transcript": "Thanks.", "reply_transcript": "You are welcome.", "reply_ms": 1500}), check=True)
            rig.speaker_capture()
            mark, plays3 = ask(lab, question)
            lab.wait(r"audio: recording at 16000 Hz", mark, timeout=120)
            third = playback(lab, "played_turn3", 1500)
            expect(third["first_second"] >= 0.9, f"the answer after the interruption does not match the bot's beeps ({third['first_second']:.3f})")
            stale = [o for o in third["odd"] if o[0] == 0 and "burst" in o[2] and o[1] < 40]
            if stale:
                lab.finding(f"the answer after an interrupted one starts with {stale[0][1]:.0f} ms of the cut answer's sound (then "
                            f"{next((o[1] for o in third['odd'] if 'silence' in o[2]), 0):.0f} ms of silence, then the answer): played_turn3.wav")
            # ... and a fourth, cut while the answer is still arriving (the fake slowed down)
            fake.ctl("config", "voice_pace=0.3", check=True)
            deaf = interrupted_turn(lab, question2, "turn 4 (answer still arriving)", "played_turn4_interrupted", "call_fourth_turn", arriving=True)
            fake.ctl("config", "voice_pace=4", check=True)
            turns = 4
        if not deaf:
            handed_on(lab, question)
            turns += 1

        # --- hang up: back in the chat, which has a row for the call
        hang_up(lab)
        rig.wait_text("Voice chat", timeout=60)
        rig.settle(5)
        row = rig.shot("call_row")
        expect(rig.find_text("Dictate", row), f"the chat is not back after the call ({row})")

        # the call's turn record (the console's `lastcall`: what to read when a call got stuck)
        mark = rig.mark()
        rig.emu.serial("lastcall")
        rig.wait_log(r"last call: \d+ turn events", timeout=60, since=mark)
        rig.wait_log(r"\d+\.\d{3} ended", timeout=60, since=mark)
        record = rig.log_plain(mark)
        with open(os.path.join(lab.dir, "lastcall.txt"), "w") as f: f.write(record)
        for part in ("server speech_started", "server speech_stopped", "server response.created", "caller heard", "caller quiet", "state bot speaking"):
            expect(part in record, f"the turn record lacks {part!r} (lastcall.txt)")
        for part in ("turn ended here", "no reply"):
            if part in record:
                lab.finding(f"the call needed the end-of-turn fallback ({part!r}, lastcall.txt): the emulator's voice detection did not end a turn")

        # the voice socket: two turns, closed by the station, and the question is in what it received
        calls = fake.get("voice/calls")
        with open(os.path.join(lab.dir, "calls.json"), "w") as f: json.dump(calls, f, indent=1)
        expect(len(calls) == 1, f"{len(calls)} calls on the voice socket")
        call = calls[0]
        text = json.dumps(call)
        expect(call.get("path") == "/v1/realtime" and call.get("turns") == turns, f"the call: path {call.get('path')}, turns {call.get('turns')}, expected {turns}")
        expect(call.get("closed_by") == "client" and call.get("close_code") == 1000, f"the call was closed by {call.get('closed_by')} with {call.get('close_code')}")
        for event in ("input_audio_buffer.speech_started", "response.output_audio.delta"):
            expect(event in text, f"the call's record lacks {event}")
        heard = os.path.join(lab.dir, "heard_call.wav")
        rec = last_recording(lab, "voice_call", heard)
        got = wav_info(heard)
        corr1, at1 = wav_find(heard, question)
        corr2, at2 = wav_find(heard, question2)
        lab.note("measurements.txt", f"uplink: the voice socket received {got['ms']:.0f} ms at {got['rate']:.0f} Hz (the microphone runs at 16 kHz and goes to the wire as it is); "
                                     f"correlation with the first question {corr1:.3f} (at {at1} ms), with the second {corr2:.3f} (at {at2} ms)")
        # (16 kHz since rc7: the service takes the caller's audio as the Core2 records it)
        expect(got["rate"] == 16000, f"the uplink recording is at {got['rate']} Hz")
        expect(max(corr1, corr2) >= 0.9, f"neither question is in the uplink recording (correlations {corr1:.3f}, {corr2:.3f})")
        # the call record the station stored, and the chat row the server made of it
        records = json.dumps(fake.get("voice/records"))
        for part in ('"agent_id": "bot_research"', '"ending": "hung-up"', "caller-speech-started", "agent-speech-stopped", "caller-interrupted"):
            expect(part in records or part.replace('": "', '":"') in records, f"the call record lacks {part}: {records[:600]}")
        with open(os.path.join(lab.dir, "voice_records.json"), "w") as f: f.write(records)
        p = fake.ctl("transcript", "bot_research", check=True)
        expect("voice-call" in p.stdout, f"the server's transcript has no call row: {p.stdout[-400:]}")
        # the chat is as alive as before the call
        fake.ctl("say", "bot_research", "Anything else?", check=True)
        rig.wait_text("Anything else?", timeout=60)
        rig.shot("chat_after_call")
        lab.mem("after the call")
        lab.finish()


# ------------------------------------------------------------------------------------------ (A4)
def call_numbers(port, name, image):
    """The numbers of a call on one image: heaps and instruction rates idle, listening and
    while the bot speaks, the speaker's output for a long answer and five short ones, stack
    marks after the call. -> the numbers (also kept as numbers.json)."""
    with Lab(name, port, image=image) as lab:
        rig, fake = lab.rig, lab.fake
        n = {"image": image, "built": image_time(image)}
        lab.seed_chats()
        lab.boot_signed_in()
        rig.wait_text("New messages: 3", timeout=120)
        rig.settle(8)
        rig.emu.sleep_emu(3.0)
        n["mem_idle"] = lab.mem("idle: signed in, connected, home screen")
        n["cpu_idle"] = lab.cpu("idle: signed in, connected, home screen")
        lab.open_chat()
        n["mem_chat"] = lab.mem("chat open")
        n["cpu_chat"] = lab.cpu("chat open, nothing happens")

        # for comparison: the microphone alone (dictation waiting for speech, nothing said)
        mark = rig.mark()
        rig.tap_text("Dictate")
        lab.wait(r"audio: recording at 16000 Hz", mark, timeout=60)
        rig.wait_text("Speak", timeout=30)
        n["mem_dictating"] = lab.mem("dictating: recording, silence")
        n["cpu_dictating"] = lab.cpu("dictating: recording, silence", 8.0)
        expect(rig.sees("Speak"), "the dictation ended by itself within ten seconds of silence")
        rig.tap_text("Cancel")
        rig.wait_text("Dictate", timeout=30)
        rig.settle(5)

        question = make_wav(os.path.join(lab.dir, "ask.wav"), 16000, "silence:800", "voice:900:3", "silence:600")
        long_ms = 16000
        fake.ctl("voice-script", json.dumps({"user_transcript": "Tell me more.", "reply_transcript": "A long answer for the measurement.", "reply_ms": long_ms}), check=True)
        rig.speaker_capture()
        start_call(lab)
        rig.settle(5)
        rig.emu.sleep_emu(1.0)
        n["mem_listening"] = lab.mem("call: listening (microphone streaming)")
        n["cpu_listening"] = lab.cpu("call: listening (microphone streaming)")
        mark, plays = ask(lab, question)
        m = lab.wait(r"audio: playing at (\d+) Hz", mark, timeout=10)
        n["play_rate"] = int(m.group(1))
        m = re.search(r"speaker: (\d+) Hz \(clock divider ([^)]*)\)", rig.log_plain())
        n["speaker_clock"] = m.group(0) if m else "(no `speaker:` line: the clock was not changed)"
        rig.wait_text("Bot is speaking", timeout=60)
        n["mem_speaking"] = lab.mem("call: the bot speaks")
        n["cpu_speaking"] = lab.cpu("call: the bot speaks")
        still = not re.search(r"audio: recording at", rig.log_plain(mark))
        n["mem_speaking_end"] = lab.mem("call: the bot speaks (after the window)")
        expect(still, "the CPU window ran past the end of the bot's answer")
        lab.wait(r"audio: recording at 16000 Hz", mark, timeout=180)
        rig.wait_text("Listening", timeout=60)
        long = playback(lab, "played_long", long_ms)
        n["long"] = {k: long[k] for k in ("rate", "sound_ms", "hz", "peak", "burst_rms", "first_second", "corr", "bursts")}
        n["long"]["odd"] = long["odd"]
        if long["sound_ms"] < long_ms - 400:
            lab.finding(f"of a {long_ms} ms answer the speaker played only {long['sound_ms']:.0f} ms")

        # the hole at the start of an answer: five short answers, each looked at
        holes = []
        for i in range(5):
            fake.ctl("voice-script", json.dumps({"user_transcript": f"Question {i + 2}.", "reply_transcript": f"Answer {i + 2}.", "reply_ms": 2000}), check=True)
            rig.speaker_capture()
            mark, _ = ask(lab, question)
            lab.wait(r"audio: recording at 16000 Hz", mark, timeout=120)
            short = playback(lab, f"played_short_{i + 1}", 2000)
            holes.append([(at, length) for at, length, what in short["odd"] if "silence" in what])
        holes.insert(0, [(at, length) for at, length, what in long["odd"] if "silence" in what])
        n["holes"] = holes
        with_hole = [h for h in holes if h]
        lab.note("measurements.txt", f"HOLES in 6 answers (1 long, 5 short): {len(with_hole)} have a hole; "
                 + "; ".join(", ".join(f"{length:.0f} ms of silence {at:.0f} ms in" for at, length in h) if h else "none" for h in holes))
        n["mem_call_end"] = lab.mem("call: listening again, after 6 answers")
        mark = hang_up(lab)
        rig.wait_text("Dictate", timeout=60)
        rig.settle(5)
        rig.emu.sleep_emu(2.0)
        n["mem_after"] = lab.mem("after the call (chat)")
        n["cpu_after"] = lab.cpu("after the call (chat open)", 6.0)
        n["stack"] = stack_after(lab, mark, timeout=600)
        lab.note("measurements.txt", f"STACK after the call: main {n['stack'][0]} of {n['stack'][1]} B, core 1 {n['stack'][2]} of {n['stack'][3]} B (high-water marks)")
        for key in ("listening", "speaking", "dictating", "chat"):
            lab.note("measurements.txt", f"CPU {key}: {(n['cpu_' + key] - n['cpu_idle']) / 1e6:+.3f} M instructions per emulated s against idle")
        lab.note("measurements.txt", "CPU: the emulator counts the instructions of both cores in one number (audio task on the APP core, "
                                     "conversation, network and TLS on the PRO core); a core waiting for an interrupt executes none")
        n["psram_low"] = lab.lowest_psram()
        with open(os.path.join(lab.dir, "numbers.json"), "w") as f: json.dump(n, f, indent=1)
        expect(n["stack"][0] < n["stack"][1] - 8192, f"the main stack is nearly exhausted after the call: {n['stack']}")
        expect(n["mem_after"][1] > 16_000, f"internal heap low-water mark over the call: {n['mem_after'][1]} B")
        lab.finish()
        return n


def ask_duplex(lab, clip, tries=3):
    """The caller speaks into an open full-duplex call until the bot answers. -> (log mark
    before the question, number of plays)."""
    rig = lab.rig
    for attempt in range(1, tries + 1):
        mark = rig.mark()
        rig.play(clip)
        try:
            lab.wait(r"call: BotSpeaking", mark, timeout=40)
            return mark, attempt
        except Failure:
            print(f"[{lab.name}] the bot did not answer the question (attempt {attempt}), asking again", flush=True)
    raise Failure(f"[{lab.name}] the bot did not answer after {tries} questions")


@test
def test_a3_call_duplex(port):
    """A full-duplex call (a board with an echo reference; skipped where calls take turns):
    both levels on the call screen, the bot's answer on the emulated speaker while the
    microphone stays open, the answer's echo starting no turn of the caller, the caller's voice
    over a long answer cutting it, hang up, the call's record."""
    if not board.DUPLEX: raise Skip("this board's calls take turns (test_a3_call)")
    with Lab("a3_call_duplex", port) as lab:
        rig, fake = lab.rig, lab.fake
        lab.seed_chats()
        lab.boot_signed_in()
        lab.open_chat()
        question = make_wav(os.path.join(lab.dir, "ask.wav"), 16000, "silence:800", "voice:900:3", "silence:600")
        question2 = make_wav(os.path.join(lab.dir, "ask2.wav"), 16000, "silence:200", "voice:1100:5", "silence:600")
        fake.ctl("voice-script", json.dumps({"user_transcript": "What is the weather?", "reply_transcript": "Sunny, plus five.", "reply_ms": 3000}), check=True)
        rig.speaker_capture()
        mark = rig.mark()
        lab.press("Call")
        lab.wait(r"ui: route Call", mark, timeout=60)
        lab.wait(r"chat: call began", mark, timeout=120)
        lab.wait(r"call: Listening", mark, timeout=120)
        rig.settle(3)
        rig.shot("call_open")
        # (a large screen is drawn in parts: the picture may be still for a moment between them)
        for text in ("Listening",) if board.ROUND else ("On the call", "You", "Bot", "Mute", "Hang up"):
            rig.wait_text(text, timeout=60)
        expect(re.search(r"audio: recording at 16000 Hz", rig.log_plain(mark)), "the call's microphone does not run at 16 kHz")
        m = re.search(r"audio: playing at (\d+) Hz", rig.log_plain(mark))
        expect(m, "the speaker is not open while the call is (full duplex)")
        play_rate = int(m.group(1))

        # --- the first turn: three seconds of the bot's voice, the microphone open throughout
        rig.speaker_capture()
        mark, plays = ask_duplex(lab, question)
        lab.wait(r"call: Listening", mark, timeout=60)
        first = playback(lab, "played_turn1", 3000, played=played_out(lab))
        lab.note("measurements.txt", f"turn 1: question played {plays} time(s); the speaker open at {play_rate} Hz")
        expect(first["rate"] == play_rate, f"the emulator's speaker ran at {first['rate']} Hz, the station opened it at {play_rate} Hz")
        expect(2850 <= first["sound_ms"] <= 3100, f"the speaker played {first['sound_ms']:.0f} ms of sound for a reply of 3000 ms")
        expect(877 <= first["hz"] <= 883, f"the strongest frequency of the playback is {first['hz']:.1f} Hz, not 880")
        expect(first["first_second"] >= 0.9, f"the first second of the playback does not match the bot's beeps (correlation {first['first_second']:.3f})")
        expect(not re.search(r"audio: recording at", rig.log_plain(mark)), "the microphone was opened again during the answer: the call took turns")
        # the answer's echo on the microphone started no turn: one speech start (the question)
        call = fake.get("voice/calls")[0]
        starts = [e for e in call.get("server_events", []) if e == "input_audio_buffer.speech_started"] if "server_events" in call else None
        cuts = len(call.get("truncations", []))
        expect(cuts == 0, f"the answer was cut {cuts} time(s) without the caller speaking: its echo reached the voice socket")
        lab.note("measurements.txt", f"turn 1: truncations {cuts}" + (f", speech starts {len(starts)}" if starts is not None else ""))

        # --- the second turn: a long answer the caller talks over (barge-in by voice)
        fake.ctl("voice-script", json.dumps({"user_transcript": "And tomorrow?", "reply_transcript": "Tomorrow it rains all day long.", "reply_ms": 9000}), check=True)
        rig.speaker_capture()
        mark, plays2 = ask_duplex(lab, question)
        rig.emu.sleep_emu(1.5)
        cut_mark = rig.mark()
        rig.play(question2)
        lab.wait(r"call: UserSpeaking", cut_mark, timeout=30)
        lab.wait(r"call: Listening", cut_mark, timeout=60)
        second = playback(lab, "played_turn2_cut", 9000, whole=False)
        call = fake.get("voice/calls")[0]
        cuts = call.get("truncations", [])
        lab.note("measurements.txt", f"turn 2: {second['sound_ms']:.0f} ms of the 9000 ms answer played; truncations {[t.get('audio_end_ms') for t in cuts]}")
        expect(len(cuts) == 1, f"the caller's voice over the answer cut it {len(cuts)} times (expected once)")
        expect(second["sound_ms"] < 6000, f"{second['sound_ms']:.0f} ms of the 9000 ms answer played after the caller spoke over it")

        # --- hang up: back in the chat, which has a row for the call
        hang_up(lab)
        # (a round glass has room for the short row only)
        rig.wait_text("Call · " if board.ROUND else "Voice chat", timeout=60)
        rig.settle(5)
        row = rig.shot("call_row")
        expect(board.ROUND or rig.find_text("Dictate", row), f"the chat is not back after the call ({row})")
        calls = fake.get("voice/calls")
        with open(os.path.join(lab.dir, "calls.json"), "w") as f: json.dump(calls, f, indent=1)
        expect(len(calls) == 1, f"{len(calls)} calls on the voice socket")
        expect(calls[0].get("closed_by") == "client" and calls[0].get("close_code") == 1000,
               f"the call was closed by {calls[0].get('closed_by')} with {calls[0].get('close_code')}")
        lab.finish()


@test
def test_a4_call_numbers(port):
    """The numbers of a call on the default image (the speaker driver follows the call's 24 kHz)."""
    if board.DUPLEX: raise Skip("this board's calls are full duplex (test_a4_call_numbers_duplex)")
    n = call_numbers(port, "a4_call_numbers", IMAGE)
    expect(n["play_rate"] == 24000 and n["long"]["rate"] == 24000, f"the default image should play a call at 24 kHz: {n['play_rate']} / {n['long']['rate']}")


@test
def test_a4_call_numbers_duplex(port):
    """The numbers of a full-duplex call (skipped where calls take turns): instruction rates
    idle, listening and while the bot speaks, the longest the audio engine waited, samples lost,
    DMA restarts, the holes in a long answer, the internal heap's lowest mark, the stacks."""
    if not board.DUPLEX: raise Skip("this board's calls take turns (test_a4_call_numbers)")
    with Lab("a4_call_numbers_duplex", port) as lab:
        rig, fake = lab.rig, lab.fake
        n = {"image": lab.image, "built": image_time(lab.image)}
        lab.seed_chats()
        lab.boot_signed_in()
        rig.settle(8)
        rig.emu.sleep_emu(3.0)
        n["mem_idle"], n["cpu_idle"] = lab.mem("idle: home screen"), lab.cpu("idle: home screen")
        lab.open_chat()
        question = make_wav(os.path.join(lab.dir, "ask.wav"), 16000, "silence:800", "voice:900:3", "silence:600")
        long_ms = 16000
        fake.ctl("voice-script", json.dumps({"user_transcript": "Tell me more.", "reply_transcript": "A long answer for the measurement.", "reply_ms": long_ms}), check=True)
        mark = rig.mark()
        lab.press("Call")
        lab.wait(r"chat: call began", mark, timeout=120)
        lab.wait(r"call: Listening", mark, timeout=120)
        rig.settle(5)
        rig.shot("call")
        rig.emu.sleep_emu(1.0)
        n["cpu_listening"] = lab.cpu("call: listening")
        rig.speaker_capture()
        asked, _ = ask_duplex(lab, question)
        n["cpu_speaking"] = lab.cpu("call: the bot speaks")
        rig.shot("speaking")
        expect(not re.search(r"call: Listening", rig.log_plain(asked)), "the window ran past the end of the bot's answer")
        lab.wait(r"call: Listening", asked, timeout=180)
        long = playback(lab, "played_long", long_ms, played=played_out(lab))
        n["holes"] = [(at, length) for at, length, what in long["odd"] if "silence" in what]
        n["sound_ms"] = long["sound_ms"]
        ended = hang_up(lab)
        m = lab.wait(r"mic: (\d+) ms of sound in (\d+) ms; (\d+) samples lost at a full queue; DMA restarts so far (\d+); longest engine gap (\d+) ms", ended, timeout=60)
        n.update(zip(("mic_ms", "open_ms", "lost", "restarts", "gap_ms"), (int(v) for v in m.groups())))
        rig.settle(5)
        n["mem_after"] = lab.mem("after the call")
        n["stack"] = stack_after(lab, ended, timeout=600)
        lab.note("measurements.txt", "AUDIO " + ", ".join(f"{k} {n[k]}" for k in ("mic_ms", "open_ms", "lost", "restarts", "gap_ms", "sound_ms", "holes")))
        lab.note("measurements.txt", f"STACK after the call: main {n['stack'][0]} of {n['stack'][1]} B, core 1 {n['stack'][2]} of {n['stack'][3]} B (high-water marks)")
        with open(os.path.join(lab.dir, "numbers.json"), "w") as f: json.dump(n, f, indent=1)
        expect(n["stack"][0] < n["stack"][1] - 8192, f"the main stack is nearly exhausted after the call: {n['stack']}")
        expect(n["mem_after"][1] > 16_000, f"internal heap low-water mark over the call: {n['mem_after'][1]} B")
        expect(n["lost"] == 0 and n["restarts"] == 0, f"the microphone lost {n['lost']} samples, the DMA was restarted {n['restarts']} times")
        lab.finish()


# ------------------------------------------------------------------------------------------ (B)
STILL = """//! A picture that never changes: the device's screenshot against the panel.
#![no_std]
#![no_main]
use m5app::prelude::*;

fn main() {
    let (w, h) = gfx::size();
    gfx::clear(rgb(8, 24, 48));
    for i in 0..8 {
        gfx::fill_rect(i * w / 8, 0, w / 8, 40, rgb((i * 36) as u8, (255 - i * 30) as u8, (i * 17 + 60) as u8));
    }
    gfx::fill_circle(w / 2, h / 2, 50, ORANGE);
    gfx::thick_line(10, h - 20, w - 10, 60, 3, CYAN);
    gfx::text_centered(w / 2, h - 40, "static picture", Font::Large, WHITE);
    gfx::frame();
    loop {
        input::wait(-1);
    }
}
m5app::app!(main, name = "still", fullscreen = true);
"""

BAD = 'fn main() { let x: u32 = "no"; }\n'


def host_test_source(name):
    """The programs of the host scenario (`crates/station/tests/apps.rs`: SPIN spins without
    ever asking for a frame, HOG fills the screen forever and listens to nobody)."""
    with open(os.path.join(ROOT, "crates/station/tests/apps.rs")) as f: text = f.read()
    m = re.search(rf'const {name}: &str = r#"(.*?)"#;', text, re.S)
    if not m: raise Failure(f"crates/station/tests/apps.rs has no constant {name}")
    return m.group(1)


def example(name, fresh=False):
    """An SDK example's source; `fresh`: with a comment no build cache has seen."""
    with open(os.path.join(EXAMPLES, name)) as f: text = f.read()
    return text + (f"// built for the test of {time.time():.3f}\n" if fresh else "")


def request_span(lab, since, text, timeout=300):
    """The station's own time stamps (ms since boot) of the start and the end of the shell
    request whose command contains `text`: -> (start, end, log position after the end)."""
    m = lab.wait(r"\((\d+)\) - cloud: request (\d+) Shell: Run [^\n]*" + re.escape(text), since, timeout=timeout)
    m2 = lab.wait(rf"\((\d+)\) - cloud: request {int(m.group(2))} finished", m.end(), timeout=timeout)
    return int(m.group(1)), int(m2.group(1)), m2.end()


def build(lab, file, out, text=None):
    """The bot writes /home/FILE (an upload request) and builds it: -> (record of the build
    request, emulated ms it took by the station's log)."""
    fake = lab.fake
    if text is not None:
        r = fake.upload(f"/home/{file}", text.encode())
        expect(not r.get("error"), f"upload of {file}: {r.get('error')}")
    mark = lab.rig.mark()
    r = fake.sh(f"cd /home && build {file} -o {out}", wait=600)
    start, end, _ = request_span(lab, mark, f"build {file}")
    return r, end - start


def install(lab, file, text, out=None):
    """Build that must succeed -> (the build's one-line summary, emulated ms)."""
    out = out or f"/apps/{file.rsplit('.', 1)[0]}.wasm"
    r, ms = build(lab, file, out, text)
    expect(r.get("exit_code") == 0, f"build {file}: exit {r.get('exit_code')}: {(r.get('stdout') or '') + (r.get('stderr') or '') + (r.get('error') or '')}")
    return (r.get("stdout") or "").strip(), ms


def apps_text(lab):
    return lab.fake.ok("apps")


def app_line(text, name):
    """One app's line of `apps` as a dict (slot, state, screen, cpu %, fuel, fuel/s, frames, up s)."""
    for line in text.splitlines():
        if line.startswith(name + " ") and " mem " in line:
            t = line.split()
            m = re.search(r"cpu ([\d.]+)%\s+fuel (\d+) \((\d+)/s(?:, (\d+)/frame)?\)\s+frames (\d+)\s+up (\d+)s", line)
            if not m: raise Failure(f"cannot read the `apps` line: {line!r}")
            return {"slot": t[1], "state": t[2], "screen": t[3], "cpu": float(m.group(1)), "fuel": int(m.group(2)), "fuel_s": int(m.group(3)),
                    "fuel_frame": int(m.group(4) or 0), "frames": int(m.group(5)), "up": int(m.group(6)), "line": line}
    return None


def run_in_background(lab, wasm, name):
    """`run WASM &`: the app takes the screen -> (emulated ms from the request to the app's
    screen, by the station's log)."""
    rig = lab.rig
    mark = rig.mark()
    out = lab.fake.ok(f"run {wasm} & echo started")
    expect("started" in out, f"run {wasm} &: {out!r}")
    m0 = lab.wait(r"\((\d+)\) - cloud: request \d+ Shell: Run [^\n]*run " + re.escape(wasm), mark, timeout=60)
    m1 = lab.wait(r"\((\d+)\) - apps: screen Some\([^\n]*" + re.escape(f'"{name}"'), mark, timeout=120)
    lab.wait(r"ui: route App", mark, timeout=60)
    return int(m1.group(1)) - int(m0.group(1))


def stop_app(lab, name):
    mark = lab.rig.mark()
    lab.fake.ok(f"stop {name}")
    lab.wait(rf"apps: {name} ended", mark, timeout=60)
    expect(not app_line(apps_text(lab), name), f"{name} is still in `apps` after `stop {name}`")


def screen_key(rig):
    """The emulator's picture, settled, in RGB565 terms."""
    rig.settle(8)
    return rgb565_key(rig.emu.screenshot_rgb()[2])


def boot_with_apps(lab, srv):
    lab.boot_signed_in()
    h = srv.health
    lab.note("measurements.txt", f"buildsrv {srv.url}: rustc {h.get('rustc')!r}, clang {h.get('clang')!r}, wasm-opt {h.get('wasm_opt')}, sandbox {h.get('sandbox')}")
    home = lab.fake.ok("home show").strip()
    expect(home.startswith("default"), f"`home show` on a fresh station: {home!r}")


@test
def test_b1_apps(port):
    """The bot writes a program, builds it on the station (a mistake comes back as compiler
    text), runs it: the app is on the glass, /dev/screen.png is what the panel shows; `home
    set` makes it the home screen, over a reset; `home set clock` restores the built-in one."""
    with Lab("b1_apps", port) as lab, BuildSrv(lab.dir) as srv:
        rig, fake = lab.rig, lab.fake
        boot_with_apps(lab, srv)
        rig.settle(8)
        builtin = rig.shot("home_builtin_clock")
        expect(rig.find_text("Chats", builtin), f"the built-in home screen is not there ({builtin})")
        rig.emu.sleep_emu(3.0)
        fresh = lab.mem("home, before any app")

        # the bot uploads clock.rs and builds it
        summary, cold_ms = install(lab, "clock.rs", example("clock.rs", fresh=True))
        expect("/apps/clock.wasm" in summary and "bytes" in summary, f"build clock.rs: {summary!r}")
        r, cached_ms = build(lab, "clock.rs", "/apps/clock.wasm")
        expect(r.get("exit_code") == 0, f"the second build of clock.rs: {r.get('exit_code')}")
        ls = fake.ok("ls -l /apps")
        expect("clock.wasm" in ls, f"ls -l /apps: {ls!r}")
        lab.note("measurements.txt", f"build clock.rs: {cold_ms} ms on the station's clock, compiler run on the build server; "
                                     f"the same source again (server cache): {cached_ms} ms; `{summary}`")
        # a mistake (written with a heredoc) comes back as compiler text
        fake.ok("cat > /home/bad.rs <<'EOF'\n" + BAD + "EOF")
        r, bad_ms = build(lab, "bad.rs", "/apps/bad.wasm")
        text = (r.get("stdout") or "") + (r.get("stderr") or "")
        with open(os.path.join(lab.dir, "build_error.txt"), "w") as f: f.write(f"$ build bad.rs -o /apps/bad.wasm   (exit {r.get('exit_code')})\n{text}")
        expect(r.get("exit_code") not in (0, None), f"a source with an error built: {r}")
        expect("error" in text and "mismatched types" in text and "bad.rs" not in fake.ok("ls /apps"), f"the compiler's text did not reach the bot: {text[:600]!r}")
        lab.note("measurements.txt", f"build of a source with an error: exit {r.get('exit_code')}, {len(text)} bytes of compiler text in {bad_ms} ms (build_error.txt)")

        # run it in the background: the app is on the glass
        before = screen_key(rig)
        load_ms = run_in_background(lab, "/apps/clock.wasm", "clock")
        rig.wait_text(time.strftime("%Y"), timeout=60)       # the clock app draws the date under its face
        rig.settle(3)
        shot = rig.shot("clock_app")
        apps = apps_text(lab)
        with open(os.path.join(lab.dir, "apps.txt"), "w") as f: f.write("$ apps   (clock.rs in the foreground)\n" + apps)
        line = app_line(apps, "clock")
        expect(line and line["slot"] == "fg" and line["state"] == "running" and line["screen"] == "visible", f"`apps`: {apps}")
        expect(rgb565_key(rig.emu.screenshot_rgb()[2]) != before, f"the app did not draw ({shot})")
        lab.note("measurements.txt", f"run /apps/clock.wasm &: {load_ms} ms from the request to the app's screen")
        # the bot's view of the screen while the second hand moves: one of the pictures the panel showed
        with Frames(rig) as frames:
            r, png = fake.download("/dev/screen.png")
        expect(not r.get("error") and png[:4] == b"\x89PNG", f"download of /dev/screen.png: {r.get('error')}")
        with open(os.path.join(lab.dir, "dev_screen_clock.png"), "wb") as f: f.write(png)
        w, h, rgb = png_to_rgb(png)
        keys = frames.keys()
        expect((w, h) == (320, 240) and rgb565_key(rgb) in keys,
               f"/dev/screen.png with the clock app ({w}x{h}) is not pixel-identical (RGB565) to any of the {len(keys)} pictures the emulator showed")
        stop_app(lab, "clock")
        lab.wait(r"ui: route Home", 0, timeout=60)

        # an app with a picture that does not change: the screenshot is the panel, pixel for pixel
        install(lab, "still.rs", STILL)
        run_in_background(lab, "/apps/still.wasm", "still")
        rig.wait_text("static picture", timeout=60)
        panel = screen_key(rig)
        rig.shot("still_app")
        r, png = fake.download("/dev/screen.png")
        expect(not r.get("error") and png[:4] == b"\x89PNG", f"download of /dev/screen.png: {r.get('error')}")
        with open(os.path.join(lab.dir, "dev_screen_still.png"), "wb") as f: f.write(png)
        expect(screen_key(rig) == panel, "the picture of the static app changed while it was downloaded")
        w, h, rgb = png_to_rgb(png)
        same = rgb565_key(rgb) == panel
        differ = 0 if same else sum(1 for a, b in zip(rgb565_key(rgb), panel) if a != b)
        expect(same, f"/dev/screen.png is not pixel-identical (RGB565) to the emulator's screenshot of the static app: {differ} channel values differ")
        lab.note("measurements.txt", f"/dev/screen.png ({len(png)} bytes) of a static fullscreen app: pixel-identical in RGB565 to the emulator's screenshot (320x240)")
        stop_app(lab, "still")

        # the home screen: the app instead of the built-in clock
        mark = rig.mark()
        fake.ok("home set /apps/clock.wasm")
        expect(fake.ok("home show").strip() == "/apps/clock.wasm", "`home show` after `home set`")
        lab.wait(r"apps: screen Some\([^\n]*\"clock\"[^\n]*Home", mark, timeout=120)
        rig.wait_text(time.strftime("%Y"), timeout=60)
        rig.settle(3)
        home = rig.shot("home_is_the_app")
        expect(not rig.find_text("Chats", home), f"the built-in home screen is still drawn ({home})")
        line = app_line(apps_text(lab), "clock")
        expect(line and line["slot"] == "home" and line["screen"] == "visible", f"`apps` with the home app: {apps_text(lab)}")
        with_home = lab.mem("home screen = clock.wasm")
        # ... also after a reset
        mark = lab.reset()
        lab.wait(r"cloud: online as a computer", mark, timeout=240)
        lab.wait(r"apps: screen Some\([^\n]*\"clock\"[^\n]*Home", mark, timeout=120)
        rig.wait_text(time.strftime("%Y"), timeout=120)
        rig.settle(3)
        again = rig.shot("home_app_after_reset")
        expect(not rig.find_text("Chats", again), f"the built-in home screen is drawn after the reset ({again})")
        fake.wait_online()
        expect(fake.ok("home show").strip() == "/apps/clock.wasm", "`home show` after the reset")
        # ... and back to the built-in clock
        mark = rig.mark()
        fake.ok("home set clock")
        expect(fake.ok("home show").strip() == "default (built-in home screen)", f"`home show` after `home set clock`: {fake.ok('home show')!r}")
        lab.wait(r"apps: screen None", mark, timeout=60)
        rig.wait_text("Chats", timeout=60)
        rig.settle(5)
        rig.shot("home_builtin_again")
        expect(not app_line(apps_text(lab), "clock"), f"clock is still loaded after `home set clock`: {apps_text(lab)}")
        rig.emu.sleep_emu(3.0)
        end = lab.mem("built-in home screen again")
        lab.note("measurements.txt", f"against the station before any app (same test, before the reset): internal {end[0] - fresh[0]:+} B, psram {end[2] - fresh[2]:+} B; "
                                     f"the home app cost internal {fresh[0] - with_home[0]} B, psram {fresh[2] - with_home[2]} B")
        if fresh[2] - end[2] > 64_000:
            lab.finding(f"after `home set clock` (built-in home screen, `apps` lists no app) {fresh[2] - end[2]} B of PSRAM are still in use "
                        f"compared with the station before any app ran (psram free {fresh[2]} -> {end[2]}; a 320x240 RGB565 picture is 153600 B)")
        lab.finish()


@test
def test_b2_app_control(port):
    """A program that only spins is ended by the watchdog (exit 124); one that hogs the screen
    and the processor is stopped by the bot, and by the user: holding key C opens the app
    menu, "Stop app" ends it. The station answers the bot within 2 s while the hog runs."""
    with Lab("b2_app_control", port) as lab, BuildSrv(lab.dir) as srv:
        rig, fake = lab.rig, lab.fake
        boot_with_apps(lab, srv)
        install(lab, "spin.rs", host_test_source("SPIN"))
        install(lab, "hog.rs", host_test_source("HOG"))

        # the watchdog
        t0 = lab.emu_s()
        r = fake.sh("run /apps/spin.wasm", wait=300)
        took = lab.emu_s() - t0
        out = (r.get("stdout") or "") + (r.get("stderr") or "")
        expect(r.get("exit_code") == 124 and "watchdog" in out, f"`run /apps/spin.wasm`: exit {r.get('exit_code')}, {out!r}")
        lab.note("measurements.txt", f"run /apps/spin.wasm: exit 124 after {took:.2f} emulated s: {out.strip().splitlines()[-1]}")
        expect(fake.ok("echo alive") == "alive\n", "echo after the watchdog")

        # the hog: the station stays responsive, the bot can stop it
        run_in_background(lab, "/apps/hog.wasm", "hog")
        rig.emu.sleep_emu(1.0)
        rig.shot("hog_running")
        times = []
        for i in range(5):
            t0 = lab.emu_s()
            expect(fake.ok(f"echo still here {i}") == f"still here {i}\n", "echo while the hog runs")
            times.append(lab.emu_s() - t0)
        apps = apps_text(lab)
        with open(os.path.join(lab.dir, "apps.txt"), "w") as f: f.write("$ apps   (hog.rs in the foreground)\n" + apps)
        line = app_line(apps, "hog")
        expect(line and line["slot"] == "fg", f"`apps` while the hog runs: {apps}")
        hog_cpu = lab.cpu("hog.wasm running (fullscreen, never waits)", 5.0)
        lab.note("measurements.txt", f"shell requests while the hog runs: {', '.join(f'{t:.2f}' for t in times)} emulated s (request to answer, as the bot sees it); "
                                     f"hog: cpu {line['cpu']} %, {line['fuel_s']} fuel/s, {line['frames']} frames in {line['up']} s")
        expect(max(times) <= 2.0, f"a shell request took {max(times):.2f} emulated s while the hog ran")
        stop_app(lab, "hog")
        lab.wait(r"ui: route Home", 0, timeout=60)

        # ... and so can the user, although the app ignores every key and touch
        run_in_background(lab, "/apps/hog.wasm", "hog")
        rig.emu.sleep_emu(1.0)
        rig.emu.tap(160, 120)
        rig.key("A")
        rig.emu.sleep_emu(0.5)
        expect(app_line(apps_text(lab), "hog"), "a tap or key A ended the hog")
        mark = rig.mark()
        rig.emu.tap(265, 262, hold=0.9)                       # key C, held
        rig.wait_text("Stop app", timeout=60)
        rig.settle(3)
        menu = rig.shot("app_menu")
        expect(rig.find_text("Hide", menu), f"the app menu has no Hide ({menu})")
        t0 = lab.emu_s()
        rig.tap_text("Stop app")
        lab.wait(r'apps: stop "hog" \(asked on the device\)', mark, timeout=60)
        lab.wait(r"apps: hog ended", mark, timeout=60)
        gone = lab.emu_s() - t0
        rig.wait_text("Chats", timeout=60)
        rig.settle(5)
        rig.shot("home_after_stop")
        expect(not app_line(apps_text(lab), "hog"), "the hog is still in `apps` after Stop app")
        lab.note("measurements.txt", f"key C held 0.9 s -> app menu -> Stop app: the app was gone {gone:.2f} emulated s after the tap")
        lab.mem("after the hog")
        lab.finish()


@test
def test_b3_app_numbers(port):
    """Heaps with clock.rs and with plasma.rs running and after they stopped, their `apps`
    lines, plasma's frames per second on the glass, instruction rates, build and load times,
    the stack after build + run."""
    with Lab("b3_app_numbers", port) as lab, BuildSrv(lab.dir) as srv:
        rig, fake = lab.rig, lab.fake
        boot_with_apps(lab, srv)
        rig.settle(8)
        rig.emu.sleep_emu(3.0)
        idle = lab.mem("idle: signed in, connected, home screen")
        cpu_idle = lab.cpu("idle: signed in, connected, home screen")

        summary, cold_ms = install(lab, "clock.rs", example("clock.rs", fresh=True))
        _, cached_ms = build(lab, "clock.rs", "/apps/clock.wasm")
        lab.note("measurements.txt", f"build clock.rs: {cold_ms} ms (compiled on the build server), again from the server's cache: {cached_ms} ms; `{summary}`")
        psummary, pcold_ms = install(lab, "plasma.rs", example("plasma.rs", fresh=True))
        lab.note("measurements.txt", f"build plasma.rs: {pcold_ms} ms; `{psummary}`")
        built = lab.mem("after the builds")
        mark_built = rig.mark()

        report = []
        for name, wasm in (("clock", "/apps/clock.wasm"), ("plasma", "/apps/plasma.wasm")):
            load_ms = run_in_background(lab, wasm, name)
            rig.emu.sleep_emu(2.0)
            rig.shot(f"{name}_running")
            running = lab.mem(f"{name}.wasm running")
            a_apps, a_t, a_state = apps_text(lab), lab.emu_s(), rig.emu.get_state()
            cpu = lab.cpu(f"{name}.wasm running")
            b_state, b_t, b_apps = rig.emu.get_state(), lab.emu_s(), apps_text(lab)
            la, lb = app_line(a_apps, name), app_line(b_apps, name)
            expect(la and lb, f"`apps` does not list {name}: {b_apps}")
            with open(os.path.join(lab.dir, "apps.txt"), "a") as f: f.write(f"$ apps   ({name} running)\n{b_apps}\n")
            fps_app = (lb["frames"] - la["frames"]) / (b_t - a_t)
            fps_panel = (b_state["board"]["lcd"]["frames"] - a_state["board"]["lcd"]["frames"]) / (b_state["time"] - a_state["time"])
            lab.note("measurements.txt", f"{name}: first run (load) {load_ms} ms from the request to the app's screen; `apps`: cpu {lb['cpu']} %, {lb['fuel_s']} fuel/s, "
                                         f"{lb['fuel_frame']} fuel/frame, {lb['frames']} frames in {lb['up']} s; over the window: {fps_app:.1f} app frames and "
                                         f"{fps_panel:.1f} panel updates (the emulator's LCD frame counter) per emulated s; "
                                         f"{(cpu - cpu_idle) / 1e6:+.3f} M instructions per emulated s against idle")
            lab.note("measurements.txt", f"{name}: heap against before the run: internal {running[0] - built[0]:+} B, psram {running[2] - built[2]:+} B")
            stop_app(lab, name)
            lab.wait(r"ui: route Home", 0, timeout=60)
            rig.settle(5)
            rig.emu.sleep_emu(1.0)
            after = lab.mem(f"after stop {name}")
            lab.note("measurements.txt", f"{name}: after the stop against before the run: internal {after[0] - built[0]:+} B, psram {after[2] - built[2]:+} B")
            report.append((name, running, after, lb, fps_app, fps_panel, cpu))
            expect(abs(after[0] - built[0]) < 6_000, f"stopping {name} did not give the internal RAM back: {built} -> {after}")
        kept = [built[2] - r[2][2] for r in report]
        expect(kept[1] - kept[0] < 24_000, f"PSRAM still in use after the stop grows with every app: {kept[0]} B after clock, {kept[1]} B after plasma")
        if max(kept) > 64_000:
            lab.finding(f"not everything is returned when an app stops: PSRAM free is {kept[0]} B lower after `stop clock` and {kept[1]} B lower after "
                        f"`stop plasma` than before the first run (`apps` lists no app; a 320x240 RGB565 picture is 153600 B); it does not grow with the second app")
        plasma = report[1]
        expect(plasma[4] >= 1 and plasma[5] >= 1, f"plasma.rs shows {plasma[4]:.1f} frames per emulated second ({plasma[5]:.1f} panel updates)")

        # what one busy core looks like in the emulator's counter: a command that only computes
        # (256 KiB: the RAM disk of a board with 2 MiB of PSRAM holds 384 kB)
        fake.ok("head -c 262144 /dev/urandom > /tmp/r.bin")
        rid = fake.enqueue({"kind": "shell", "command": "for i in " + " ".join(str(i) for i in range(96)) + "; do sha256sum /tmp/r.bin; done"})
        rig.emu.sleep_emu(1.0)
        cpu_busy = lab.cpu("for comparison: sha256sum in a loop (the PRO core computes)", 5.0)
        busy_still = fake.get(f"requests/{rid}?events=0").get("state") != "done"
        fake.ctl("cancel", rid)
        fake.result(rid, wait=600)
        fake.ok("rm /tmp/r.bin")
        lab.note("measurements.txt", ("" if busy_still else "(the command ended inside the window: a lower bound) ") +
                 f"a shell command that only computes: {cpu_busy / 1e6:.1f} M instructions per emulated s; plasma.rs is {100 * (plasma[6] - cpu_idle) / max(cpu_busy - cpu_idle, 1):.0f} % of that, "
                 f"clock.rs {100 * (report[0][6] - cpu_idle) / max(cpu_busy - cpu_idle, 1):.0f} %")
        stack = stack_after(lab, mark_built, timeout=600)
        lab.note("measurements.txt", f"STACK after build + run: main {stack[0]} of {stack[1]} B, core 1 {stack[2]} of {stack[3]} B (high-water marks)")
        expect(stack[0] < stack[1] - 12_000, f"the main stack is not well below its size after build + run: {stack[0]} of {stack[1]} B")
        lab.mem("at the end")
        lab.finish()


# ------------------------------------------------------------------------------------------ (E1)
class TimeSource:
    """The plain-HTTP time source the image asks at every connect (the port fakegrok's HTTP
    listener usually has), served by the test: `Date` = now + `offset` seconds. `stop()`:
    nobody listens there."""
    def __init__(self, port, offset=0.0):
        self.port, self.offset, self.hits, self.srv = port, offset, 0, None
        self.start(offset)

    def start(self, offset=0.0):
        import email.utils, http.server
        self.stop()
        self.offset = offset
        outer = self

        class H(http.server.BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"
            def _answer(self):
                outer.hits += 1
                self.send_response_only(204)
                self.send_header("Date", email.utils.formatdate(time.time() + outer.offset, usegmt=True))
                self.send_header("Content-Length", "0")
                self.send_header("Connection", "close")
                self.end_headers()
            do_HEAD = do_GET = _answer
            def log_message(self, *a): pass

        http.server.ThreadingHTTPServer.allow_reuse_address = True
        self.srv = http.server.ThreadingHTTPServer(("0.0.0.0", self.port), H)
        threading.Thread(target=self.srv.serve_forever, daemon=True).start()

    def stop(self):
        if self.srv:
            self.srv.shutdown()
            self.srv.server_close()
            self.srv = None


def utc(unix): return time.strftime("%Y-%m-%d %H:%M:%S UTC", time.gmtime(unix))


@test
def test_e1_certificate_dates(port):
    """Certificate dates are checked against the station's clock: with the clock twenty years
    ahead every TLS connection is refused ("has expired") and the sign-in screen says it cannot
    reach the server; an RTC that was never set or says a time before the image was built is
    "no clock": the plain-HTTP time source is asked, and without one the station waits and
    opens no TLS connection; with a good time it signs in."""
    from fakegrok import PORT as FAKE_PORT, STATE_DIR
    twenty_years = 20 * 365.25 * 86400
    with Lab("e1_certificate_dates", port, fake_http_port=18176) as lab:
        rig, fake = lab.rig, lab.fake
        source = TimeSource(FAKE_PORT + 1)
        try:
            p = subprocess.run(["openssl", "x509", "-noout", "-startdate", "-enddate", "-in", os.path.join(STATE_DIR, "leaf.pem")], capture_output=True, text=True)
            lab.note("measurements.txt", "fakegrok's certificate: " + " ".join(p.stdout.split("\n")) if p.returncode == 0 else "fakegrok's certificate: (no openssl to print its dates)")

            def tls_requests():
                return len([r for r in fake.get("log?limit=100000&headers=0") if r.get("tls")])

            def boot(rtc_unix, label):
                """Set the RTC chip, press reset: -> the log mark of the new boot."""
                rig.emu.board(t="rtc", unix=int(rtc_unix))
                mark = rig.mark()
                rig.emu.reset()
                lab.reboots += 1
                m = lab.wait(r"boot: RTC time (\d+)|station: settings loaded", mark, timeout=180)
                said = f"the firmware read {m.group(1).decode()} ({utc(int(m.group(1)))})" if m.group(1) else "the firmware printed no RTC time (it reads as not set)"
                lab.note("measurements.txt", f"{label}: RTC set to {int(rtc_unix)} ({utc(rtc_unix)}); {said}")
                lab.wait(r'wifi: connected ssid="M5EMU"', mark, timeout=180)
                return mark

            # --- as it comes: the emulator's RTC has the host's time, the fake its normal certificate
            lab.wait(r"signin: code ready", 0, timeout=240)
            rig.wait_text("Grok sign-in", timeout=60)
            rig.settle(5)
            rig.shot("normal_clock_code")
            expect(not re.search(r"tls: [^\n]*certificate", rig.log_plain()), "a certificate was refused with the right clock")
            lab.note("measurements.txt", f"normal clock: sign-in code on the screen, {tls_requests()} TLS requests served, no `tls:` line")

            # --- the clock twenty years ahead (RTC and time source agree): everything is refused
            source.start(twenty_years)
            before = tls_requests()
            mark = boot(time.time() + twenty_years, "clock 20 years ahead")
            m = lab.wait(r"tls: ([^\s:]+): ([^\n]*has expired[^\n]*)", mark, timeout=240)
            rig.wait_text("Cannot reach the server", timeout=240)
            rig.settle(5)
            shot = rig.shot("clock_ahead_cannot_reach")
            rig.emu.sleep_emu(10.0)
            text = rig.log_plain(mark)
            refused = re.findall(r"tls: [^\n]*has expired[^\n]*", text)
            expect("signin: code ready" not in text and "cloud: signed in" not in text, "the station got a sign-in code although the certificate has expired by its clock")
            expect(tls_requests() == before, f"the backend served {tls_requests() - before} TLS request(s) to a station whose clock says the certificate has expired")
            m2 = re.search(r"time: set ([^\n]*)", text)
            lab.note("measurements.txt", f"clock 20 years ahead: `{plain(m.group(0))}` {len(refused)} time(s) in the first seconds, 0 TLS requests reached the backend, "
                                         f"no sign-in code; the screen says 'Cannot reach the server' ({os.path.basename(shot)}); " + (f"time: set {m2.group(1).strip()}" if m2 else "no `time: set` line"))

            # --- an RTC that was never set (zero = 2000-01-01) and a good time source: normal
            source.start(0)
            mark = boot(946684800, "RTC never set (2000-01-01), good time source")
            lab.wait(r"time: set ", mark, timeout=240)
            m = lab.wait(r"signin: code ready: ([^\s\x1b]+)" + EOL, mark, timeout=240)
            rig.wait_text("Grok sign-in", timeout=60)
            lab.poll("a QR code on the sign-in screen", lambda: hostsim("qr", rig._peek()).returncode == 0, timeout=120)
            rig.shot("rtc_unset_good_source_code")
            text = rig.log_plain(mark)
            expect(not re.search(r"tls: [^\n]*certificate", text), "a certificate was refused after the time source had answered")
            lab.note("measurements.txt", "RTC never set + good time source: " + re.search(r"time: set [^\n]*", text).group(0).strip() + "; sign-in code on the screen, no `tls:` line"
                     + ("; `cloud: no wall clock yet` was logged first" if "no wall clock yet" in text else ""))

            # --- an RTC before the image's build date and no time source: no clock, no TLS
            source.stop()
            before = tls_requests()
            mark = boot(1577836800, "RTC before the build date (2020-01-01), no time source")
            lab.wait(r"cloud: no wall clock yet", mark, timeout=240)
            rig.emu.sleep_emu(20.0)
            rig.settle(5)
            waiting = rig.shot("no_clock_waiting")
            says = "the screen says 'Cannot reach the server'" if rig.find_text("Cannot reach the server", waiting) else "the screen does not say why (boot splash)"
            if not rig.find_text("Cannot reach the server", waiting):
                lab.finding(f"without a wall clock the station waits on a screen that does not say so ({waiting})")
            text = rig.log_plain(mark)
            expect("tls:" not in text and "signin: code ready" not in text, f"TLS activity without a clock:\n{text[-800:]}")
            expect(tls_requests() == before, f"{tls_requests() - before} TLS request(s) reached the backend from a station without a clock")
            lab.note("measurements.txt", f"RTC 2020 + no time source: `cloud: no wall clock yet (certificates cannot be checked): waiting`, 20 emulated s later still no TLS "
                                         f"connection (0 requests at the backend, no `tls:` line); {says} ({os.path.basename(waiting)})")
            # ... the time source appears: the station goes on by itself and signs in
            source.start(0)
            lab.wait(r"time: set ", mark, timeout=240)
            m = lab.wait(r"signin: code ready: ([^\s\x1b]+)" + EOL, mark, timeout=240)
            url = plain(m.group(1))
            pending = [l for l in fake.get("logins") if l["state"] == "pending" and l["uuid"] in url]
            expect(len(pending) == 1, f"the backend has no pending login for {url}")
            rig.wait_text("Grok sign-in", timeout=60)
            rig.shot("rtc_2020_good_source_code")
            fake.approve(pending[0]["short_code"])
            lab.wait(r"cloud: signed in", mark, timeout=240)
            lab.answer_skill(False, mark)
            lab.online(mark)
            code, out, err = fake.exec("date; echo ok", approve=True)
            expect(code == 0 and out.endswith("ok\n"), f"a command after the sign-in: {code} {out!r} {err!r}")
            lab.note("measurements.txt", f"RTC 2020, then the time source answers ({source.hits} requests so far): " + re.search(r"time: set [^\n]*", rig.log_plain(mark)).group(0).strip()
                                         + f"; signed in, online; `date` on the station: {out.splitlines()[0]}")
            rig.settle(5)
            rig.shot("signed_in_home")
        finally:
            source.stop()
        lab.fake.assert_clean()
        st = rig.check_health(reboots=lab.reboots)
        errors = re.findall(r"ERROR \(\d+\)[^\n]*", rig.log_plain())
        if errors: lab.note("measurements.txt", f"ERROR lines in the log ({len(errors)}): " + " | ".join(dict.fromkeys(e[:160] for e in errors)))
        if lab.findings: raise Failure(f"[{lab.name}] " + "\n".join(lab.findings))


# ------------------------------------------------------------------------------------------ (D1)
WAKEWORD_CLI = os.environ.get("WAKEWORD_CLI", os.path.join(ROOT, ".target/host/release/wakeword-cli"))
WW_EVALSET = os.path.join(os.environ.get("WAKEWORD_DATA", os.path.join(ROOT, ".target/wakeword-data")), "evalset")


def wake_clips(kind, fires, want):
    """Clips of the evaluation set on which the detector itself (the crate's host tool, at the
    relaxed preset the station listens with) does or does not fire: -> [(path, peak score)]."""
    out = []
    for path in sorted(os.listdir(os.path.join(WW_EVALSET, kind))):
        full = os.path.join(WW_EVALSET, kind, path)
        p = subprocess.run([WAKEWORD_CLI, "detect", full, "--sensitivity", "relaxed"], capture_output=True, text=True)
        m = re.search(r"(\d+) detection\(s\), peak score (\d+)", p.stdout)
        if not m: raise Failure(f"wakeword-cli detect {full}: {p.stdout[-300:]} {p.stderr[-300:]}")
        if (int(m.group(1)) > 0) == fires and (not fires or int(m.group(2)) >= 250):
            out.append((full, int(m.group(2))))
            if len(out) == want: return out
    raise Failure(f"the evaluation set has only {len(out)} {kind} clips with fires = {fires}")


def short_phrase(lab, path):
    """A phrase clip cut down to the phrase (0.1 s of silence, from a quarter second before
    the sound to just after the point at which the detector fires): for saying it twice in
    quick succession. The host detector must fire on the short clip too."""
    p = subprocess.run([WAKEWORD_CLI, "detect", path, "--sensitivity", "relaxed"], capture_output=True, text=True)
    at = float(re.search(r"detection at ([\d.]+) s", p.stdout).group(1))
    pcm, rate = read_wav(path)
    start = next(i for i, v in enumerate(pcm) if abs(v) >= 1500)
    out = os.path.join(lab.dir, "short_" + os.path.basename(path))
    write_wav(out, [0] * (rate // 10) + pcm[max(0, start - rate // 4):int((at + 0.15) * rate)], rate)
    p = subprocess.run([WAKEWORD_CLI, "detect", out, "--sensitivity", "relaxed"], capture_output=True, text=True)
    m = re.search(r"(\d+) detection\(s\), peak score (\d+)", p.stdout)
    return (out, int(m.group(2))) if m and int(m.group(1)) > 0 else None


def say_phrase(lab, clips, tries=4):
    """Say "Hey Grok" until the station hears it (another clip each time): -> (log mark before
    the clip that worked, clip path, clips played)."""
    rig = lab.rig
    for n in range(tries):
        path = clips[n % len(clips)][0]
        mark = rig.mark()
        rig.play(path)
        if lab.wait_emu(r"wake: heard the phrase", mark, 4.0): return mark, path, n + 1
        print(f"[{lab.name}] the station did not hear {os.path.basename(path)}, saying it again", flush=True)
    raise Failure(f"[{lab.name}] the station did not hear the phrase in {tries} clips the detector fires on")


def relisten(lab, since):
    """After a detection (or a call) the station listens again; the log says so when the
    microphone is reopened."""
    if not lab.wait_emu(r"wake: listening", since, 20.0):
        lab.note("measurements.txt", "(no new `wake: listening` line within 20 emulated s after that detection)")


def wake_loads(text):
    """(percent of one core, worst chunk in us) of every `wake: load` line."""
    return [(float(a), int(b)) for a, b in re.findall(r"wake: load ([\d.]+)% of one core \(\d+ samples, worst chunk (\d+) us\)", text)]


@test
def test_d1_wake_word(port):
    """"Hey Grok": on by default (as a message); off, then on again in Settings (after a
    question), as a call; the phrase and
    a sentence right behind it -> "Calling <bot>" while the call is set up and the speech
    service confirms -> the buffered sentence and the live microphone on the voice socket, the
    bot answers; the service disagrees -> withdrawn without a word; a tap on the card -> no
    call; other speech -> nothing. Then the numbers: the detector's load, instruction rate,
    heaps, ten minutes armed."""
    if not os.path.isdir(os.path.join(WW_EVALSET, "positive")):
        raise Skip(f"no wake-word evaluation set in {WW_EVALSET}")
    if not os.path.exists(WAKEWORD_CLI):
        raise Skip(f"{WAKEWORD_CLI} is missing (tests/run.sh stage3 builds it from crates/wakeword)")
    minutes = float(os.environ.get("WAKE_SOAK_MINUTES", "10"))
    with Lab("d1_wake_word", port) as lab:
        rig, fake = lab.rig, lab.fake
        phrases = wake_clips("positive", True, 4)
        other = wake_clips("negative", False, 1)[0][0]
        pcm, rate = read_wav(other)
        other15 = write_wav(os.path.join(lab.dir, "other_speech_15s.wav"), pcm[:15 * rate], rate)
        lab.note("measurements.txt", "phrase clips (detector's peak score on the host, relaxed): " + ", ".join(f"{os.path.basename(p)} {s}" for p, s in phrases)
                                     + f"; other speech: the first 15 s of {os.path.basename(other)}")
        lab.seed_chats()
        lab.boot_signed_in()
        rig.wait_text("New messages: 3", timeout=120)
        rig.settle(8)
        rig.emu.sleep_emu(3.0)
        expect(re.search(r"wake: listening \(\w+\)", rig.log_plain()), "the station does not listen for the wake word although it is on by default")
        state = lambda: dict(re.findall(r"(\w+): (\S+)", fake.ok("cat /proc/wake")))
        expect(state().get("action") == "message", f"the default action is not a message: {state()}")

        # Settings -> "Hey Grok" -> off (no question)
        lab.open_settings()
        rig.scroll_to_text("Hey Grok")
        rig.settle(5)
        mark = rig.mark()
        rig.tap_text("Hey Grok")
        lab.wait(r"wake: listening mode 0", mark, timeout=60)
        rig.settle(5)
        rig.shot("settings_hey_grok_off")
        lab.back_home()
        rig.emu.sleep_emu(3.0)
        idle = lab.mem("idle: signed in, home, wake word off")
        cpu_idle = lab.cpu("idle: signed in, home, wake word off")

        # Settings (still scrolled to "Hey Grok") -> "Hey Grok" -> the question -> "Turn on";
        # the action: a call
        mark = rig.mark()
        rig.key("C")
        lab.wait(r"ui: route Settings", mark, timeout=60)
        rig.scroll_to_text("Hey Grok")
        rig.settle(5)
        mark = rig.mark()
        rig.tap_text("Hey Grok")
        rig.wait_text("Turn on", timeout=60)
        rig.settle(5)
        q = rig.shot("wake_question")
        expect(rig.find_text("Listen for", q), f"the question is not on the screen ({q})")
        expect("wake: listening (" not in rig.log_plain(mark), "listening started before the question was answered")
        mark = rig.mark()
        rig.tap_text("Turn on")
        m = lab.wait(r"wake: listening \((\w+)\)", mark, timeout=60)
        preset = m.group(1).decode()
        rig.settle(5)
        rig.scroll_to_text("Hey Grok action")
        rig.settle(5)
        rig.tap_text("Hey Grok action")
        rig.wait_text("Call", timeout=30)
        rig.settle(5)
        rig.shot("settings_hey_grok_on")
        expect(state().get("action") == "call", f"the action is not a call: {state()}")
        lab.back_home()
        rig.emu.sleep_emu(3.0)
        armed = lab.mem("armed: listening for the phrase")
        cpu_armed = lab.cpu("armed: listening for the phrase")
        lab.note("measurements.txt", f"wake word on: `wake: listening ({preset})`; against off: internal {armed[0] - idle[0]:+} B, psram {armed[2] - idle[2]:+} B, "
                                     f"{(cpu_armed - cpu_idle) / 1e6:+.3f} M instructions per emulated s")

        # (1) the phrase and a sentence right behind it, and the speech service agrees: the call is
        # set up while the user talks, the sentence reaches the voice socket from its beginning,
        # nothing is played while the microphone is open, the bot answers the sentence
        sentence = make_wav(os.path.join(lab.dir, "sentence.wav"), 16000, "voice:2600:17", "silence:900")
        phrase_pcm, _ = read_wav(phrases[0][0])
        sentence_pcm, _ = read_wav(sentence)
        said = write_wav(os.path.join(lab.dir, "phrase_and_sentence.wav"), phrase_pcm + sentence_pcm, 16000)
        fake.ctl("stt-script", "Hey, Grok. What", check=True)
        fake.ctl("voice-script", json.dumps({"user_transcript": "What is the weather like?", "reply_transcript": "Sunny.", "reply_ms": 2000}), check=True)
        # (the backend takes a moment over the call's set-up, as the real one does: the user is
        # in mid-sentence when the line is up, and the card can be seen)
        fake.ctl("fault", json.dumps({"target": "MintSandVoiceCallSecret", "times": 1, "delay_ms": 2500, "action": "pass"}), check=True)
        rig.speaker_capture()
        mark = rig.mark()
        # (the card is up while the clip is still being played: every picture the panel shows
        # meanwhile is kept and looked at afterwards)
        with Frames(rig) as frames:
            rig.play(said)
            m = lab.wait(r'wake: calling "([^"]*)"', mark, timeout=60)
            lab.wait(r"wake: the call is live", mark, timeout=120)
        bot = m.group(1).decode()
        calling = None
        for bmp in frames.seen:
            path = os.path.join(lab.dir, ".frame.png")
            w, h, rgb = bmp_to_rgb(bmp)
            with open(path, "wb") as f: f.write(png_from_rgb(w, h, rgb))
            if rig.find_text("Calling", path) and rig.find_text(bot, path):
                rig.shots += 1
                calling = os.path.join(lab.dir, f"{rig.shots:02d}_calling_card.png")
                os.replace(path, calling)
                break
        expect(calling, f"none of the {len(frames.seen)} pictures the panel showed between the phrase and the call has the card 'Calling {bot}'")
        lab.wait(r"wake: confirmed by the speech service", mark, timeout=120)
        m = lab.wait(r"\((\d+)\) - wake: the line is up: (\d+) ms of buffered speech first \(waited (\d+) ms for a pause", mark, timeout=120)
        up_ms, buffered, waited = int(m.group(1)), int(m.group(2)), int(m.group(3))
        heard_ms = int(lab.wait(r"\((\d+)\) - wake: heard the phrase", mark, timeout=10).group(1))
        lab.wait(r"wake: the call is live", mark, timeout=60)
        lab.wait(r"ui: route Call", mark, timeout=60)
        rig.wait_text("Hang up", timeout=60)
        rig.shot("call_started_by_voice")
        # the bot answers what was said (the turn ended on the sentence's end)
        lab.wait(r"audio: playing at \d+ Hz", mark, timeout=120)
        before_answer = rig.log_plain(mark).split("audio: playing at")[0]
        buzzes = before_answer.count("haptic: buzz")
        vib = rig.emu.get_state().get("board", {}).get("outputs", {})
        lab.wait(r"audio: recording at 16000 Hz", rig.mark(), timeout=120)      # played out: the caller's turn
        answer = playback(lab, "answer_to_the_sentence", 2000)
        expect(buzzes == 2, f"{buzzes} buzzes of the vibration motor before the bot's answer (the acknowledgement and 'you are live')")
        # (nothing but the bot's voice came out of the speaker: no chime. The answer itself may be
        # cut short — the test's "user" talks on after a pause the backend took for the end.)
        expect(answer["first_second"] >= 0.9 and 300 <= answer["sound_ms"] <= 2200,
               f"what the speaker played after the phrase is not the bot's answer alone (a chime?): {answer['sound_ms']:.0f} ms, correlation {answer['first_second']:.3f}")
        heard = os.path.join(lab.dir, "confirmation_clip.wav")
        rec = last_recording(lab, "transcribe_audio", heard)
        hang_up_mark = rig.mark()
        rig.tap_text("Hang up")
        lab.wait(r"chat: call ended", hang_up_mark, timeout=120)
        relisten(lab, hang_up_mark)
        lab.wait(r"ui: route Home", hang_up_mark, timeout=60)     # the call was on top of the home screen
        rig.wait_text("Chats", timeout=60)
        rig.settle(5)
        calls = fake.get("voice/calls")
        expect(len(calls) == 1 and calls[0].get("closed_by") == "client", f"the call on the voice socket: {len(calls)} call(s)")
        expect(calls[0].get("turns") >= 1 and "response.create" not in json.dumps(calls[0].get("client_events")),
               f"the call: {calls[0].get('turns')} turn(s); a greeting was asked for: {'response.create' in json.dumps(calls[0].get('client_events'))}")
        uplink = os.path.join(lab.dir, "heard_call.wav")
        last_recording(lab, "voice_call", uplink)
        corr, at = wav_find(uplink, sentence)
        first300 = write_wav(os.path.join(lab.dir, "sentence_start.wav"), sentence_pcm[:4800], 16000)
        corr0, at0 = wav_find(uplink, first300)
        lab.note("measurements.txt", f"(1) phrase + sentence without a pause -> heard -> 'Calling {bot}' (no countdown, no chime; vibration outputs the emulator reports: {vib}) "
                                     f"-> the service said {rec.get('transcript')!r} (clip of {rec.get('duration_ms')} ms) -> line up {up_ms - heard_ms} ms after the detection, "
                                     f"{buffered} ms of buffered speech handed over first (waited {waited} ms for a pause) -> live; on the voice socket the sentence is found "
                                     f"{at} ms in with correlation {corr:.3f}, its first 300 ms {at0} ms in with {corr0:.3f}; the bot answered it ({answer['sound_ms']:.0f} ms played)")
        # (That nothing is lost or doubled across the seam is proven by the host test, sample for
        # sample. Here the audio itself is only measured, not judged: the emulated microphone
        # loses samples whenever the emulator falls behind real time, and it does while the
        # call's TLS handshakes run on the other emulated core — the correlations differ from
        # run to run. What is judged: speech was handed over, and the bot answered it.)
        expect(buffered >= 1500, f"only {buffered} ms of buffered speech were handed to the call although the user spoke for 2.6 s before the line was up")
        lab.note("measurements.txt", f"(1) audio on the voice socket, for the record: whole sentence correlation {corr:.3f} at {at} ms, its first 300 ms {corr0:.3f} at {at0} ms "
                                     f"(sample-exact in the host test; the emulated microphone drops samples under load)")

        # (2) the service hears something else: everything is withdrawn without a word, and
        # nothing of what was said behind the phrase reaches the voice socket
        rig.emu.sleep_emu(6.0)
        fake.ctl("stt-script", "They grow up so fast.", check=True)
        mark = rig.mark()
        rig.play(said)
        lab.wait(r"wake: heard the phrase", mark, timeout=60)
        lab.wait(r"wake: not the phrase", mark, timeout=120)
        rig.wait_no_text("Calling", timeout=60)
        rig.shot("withdrawn")
        relisten(lab, mark)
        rig.emu.sleep_emu(4.0)
        text = rig.log_plain(mark)
        expect("wake: the call is live" not in text and "ui: route Call" not in text, "a call came about although the speech service heard another sentence")
        calls = fake.get("voice/calls")
        expect(all(c.get("audio_appends") == 0 for c in calls[1:]), f"audio reached the voice socket although the phrase was rejected: {[c.get('audio_appends') for c in calls]}")
        expect(len(fake.get("voice/records")) == 1, "a rejected detection left a call record")
        lab.note("measurements.txt", f"(2) phrase + sentence, the service says 'They grow up so fast.': `wake: not the phrase`, the card disappears, no audio on the voice socket "
                                     f"({len(calls) - 1} socket(s) opened and closed without audio), no call record")
        calls_so_far = len(calls)

        # (3) the user taps on the card: no call, although the service agrees (the line is slow)
        rig.emu.sleep_emu(6.0)
        fake.ctl("stt-script", "Hey Grok", check=True)
        fake.ctl("fault", json.dumps({"target": "MintSandVoiceCallSecret", "times": 1, "delay_ms": 8000, "action": "pass"}), check=True)
        mark, clip, n = say_phrase(lab, phrases)
        rig.wait_text("Calling", timeout=30)
        # (the tap comes after the service's answer, as this step means: a tap that came first
        # would drop the check, and its scripted answer would be left for step 3b)
        lab.wait(r"wake: confirmed by the speech service", mark, timeout=30)
        rig.shot("card_before_tap")
        rig.emu.tap(160, 200)
        lab.wait(r"wake: cancelled", mark, timeout=60)
        rig.wait_no_text("Calling", timeout=60)
        relisten(lab, mark)
        rig.emu.sleep_emu(10.0)
        text = rig.log_plain(mark)
        expect("wake: the call is live" not in text, "a call came about although the card was cancelled with a tap")
        expect(len(fake.get("voice/calls")) == calls_so_far, "another call reached the voice socket")
        lab.note("measurements.txt", f"(3) phrase (clip {n}), a tap on the card: `wake: cancelled`, no call")

        # (3b) said twice in quick succession: one clip per four seconds goes to the service; the
        # second detection is not sent, the call goes ahead on the user's word alone
        rig.emu.sleep_emu(6.0)
        shorts = [c for c in (short_phrase(lab, p) for p, _ in phrases) if c]
        expect(shorts, "no phrase clip can be cut short for the host detector")
        limited = None
        for attempt in range(3):
            fake.ctl("stt-script", "They grow up so fast.", check=True)
            sent_before = len(fake.log("TranscribeAudio"))
            mark, clip, n = say_phrase(lab, phrases)
            m = lab.wait(r"\((\d+)\) - wake: (not the phrase|the call is live)", mark, timeout=120)
            expect(m.group(2) == b"not the phrase", "the first of two phrases was not rejected by the service")
            again = rig.mark()
            for short, _ in shorts[:2]:
                rig.play(short)
                if lab.wait_emu(r"wake: heard the phrase", again, 1.5): break
            if not re.search(rb"wake: heard the phrase", rig.emu.uart[again:]):
                rig.emu.sleep_emu(6.0)
                continue
            m2 = lab.wait(r"\((\d+)\) - wake: (not confirmed by the speech service \(rate limit\)|asking the speech service[^\n]*)", again, timeout=30)
            if m2.group(2).startswith(b"not confirmed"):
                limited = (int(m2.group(1)) - int(m.group(1)), plain(m2.group(2)).strip(), sent_before)
                break
            # the second phrase came later than the limit's gap: it was sent (and is rejected); again
            lab.wait(r"wake: not the phrase", again, timeout=120)
            rig.emu.sleep_emu(6.0)
        expect(limited, "two phrases in quick succession never hit the confirmation's rate limit in three attempts")
        lab.wait(r"wake: the call is live", again, timeout=120)
        rig.wait_text("Hang up", timeout=60)
        end = rig.mark()
        rig.tap_text("Hang up")
        lab.wait(r"chat: call ended", end, timeout=120)
        lab.wait(r"ui: route Home", end, timeout=60)
        rig.wait_text("Chats", timeout=60)
        expect(len(fake.log("TranscribeAudio")) == limited[2] + 1, "the second of two quick phrases was sent to the speech service")
        counters = dict(re.findall(r"(\w+): (\S+)", fake.ok("cat /proc/wake")))
        expect(int(counters.get("not_sent_rate_limit", 0)) >= 1, f"/proc/wake does not count the detection that was not sent: {counters}")
        lab.note("measurements.txt", f"(3b) the phrase again {limited[0]} ms after a rejection: `wake: {limited[1]}`, no second TranscribeAudio request, the call goes ahead "
                                     f"(as designed); /proc/wake not_sent_rate_limit {counters.get('not_sent_rate_limit')}")
        rig.emu.sleep_emu(5.0)

        # (4) other speech: nothing
        mark = rig.mark()
        rig.play(other15)
        rig.emu.sleep_emu(2.0)
        text = rig.log_plain(mark)
        expect("wake: heard" not in text and "chat: call began" not in text, f"15 s of other speech woke the station:\n{text[-400:]}")
        lab.note("measurements.txt", "(4) 15 s of other speech (evalset/negative): no detection")

        # (5) armed for ten minutes with nothing said
        rig.settle(5)
        mark = rig.mark()
        t0 = lab.emu_s()
        first = lab.mem("armed, start of the quiet minutes")
        cpu_quiet = lab.cpu("armed, nothing said (after the calls)")
        end = time.time() + minutes * 60 * 10 + 300
        while lab.emu_s() - t0 < minutes * 60:
            if time.time() > end: raise Failure(f"the emulator is too slow: {(lab.emu_s() - t0) / 60:.1f} of {minutes} minutes")
            time.sleep(2)
        last = lab.mem(f"armed, after {minutes:.0f} quiet minutes")
        text = rig.log_plain(mark)
        loads = wake_loads(text)
        expect("wake: heard" not in text and "chat: call began" not in text, "a false detection in the quiet minutes")
        expect(loads, "no `wake: load` line while armed")
        heaps = [(int(a), int(b)) for a, b in re.findall(r"MEM idle\s+internal free\s+(\d+) \(min\s+\d+\)\s+psram free\s+(\d+)", text)]
        stack = [tuple(int(v) for v in m) for m in re.findall(cloud.STACK_RX, rig.log_plain())][-1]
        lab.note("measurements.txt", f"(5) {minutes:.0f} emulated minutes armed, nothing said: no detection; `wake: load` {len(loads)} lines: "
                                     f"{min(l[0] for l in loads):.1f}-{max(l[0] for l in loads):.1f} % of one core (mean {sum(l[0] for l in loads) / len(loads):.1f} %), "
                                     f"worst chunk {max(l[1] for l in loads)} us; {(cpu_quiet - cpu_idle) / 1e6:+.3f} M instructions per emulated s against wake word off; "
                                     f"internal free {first[0]} -> {last[0]}, psram free {first[2]} -> {last[2]} "
                                     f"({len(heaps)} heartbeats: internal {min(h[0] for h in heaps)}-{max(h[0] for h in heaps)}, psram {min(h[1] for h in heaps)}-{max(h[1] for h in heaps)})")
        lab.note("measurements.txt", f"STACK (last heartbeat): main {stack[0]} of {stack[1]} B, core 1 {stack[2]} of {stack[3]} B")
        expect(abs(last[0] - first[0]) <= 2048 and abs(last[2] - first[2]) <= 16_384, f"the heaps moved in the quiet minutes: {first} -> {last}")
        proc = fake.ok("cat /proc/wake")
        with open(os.path.join(lab.dir, "proc_wake.txt"), "w") as f: f.write("$ cat /proc/wake\n" + proc)
        lab.note("measurements.txt", "/proc/wake: " + " | ".join(proc.strip().splitlines()))
        lab.finish()


# ------------------------------------------------------------------------------------------
def suite_psram(prefix="s3_"):
    """The largest PSRAM use any test's log of the suite shows: (bytes in use, lowest free, test)."""
    worst = None
    for d in sorted(os.listdir(EVIDENCE)):
        path = os.path.join(EVIDENCE, d, "uart0.log")
        if not d.startswith(prefix) or not os.path.exists(path): continue
        with open(path, "rb") as f: text = plain(f.read())
        lows = [int(v) for v in re.findall(r"psram free\s+\d+ \(min\s+(\d+)\)", text)]
        if lows and (worst is None or min(lows) < worst[1]): worst = (PSRAM_TOTAL - min(lows), min(lows), d)
    return worst


def main(tests=None, prefix="s3_", stage="stage-3", port_base=None, script=None):
    """Run the suite (`tests`: the list of test functions; the later suites reuse this)."""
    TESTS = tests if tests is not None else globals()["TESTS"]
    PORT_BASE = port_base if port_base is not None else globals()["PORT_BASE"]
    script = script or os.path.abspath(__file__)
    if len(sys.argv) == 4 and sys.argv[1] == "--one":
        fn = next(t for t in TESTS if t.__name__ == sys.argv[2])
        try:
            fn(int(sys.argv[3]))
        except Skip as e:
            print(f"SKIPPED: {e}", flush=True)
            sys.exit(77)
        except (Failure, FakeError) as e:
            print(f"FAILURE: {e}", flush=True)
            sys.exit(1)
        sys.exit(0)

    words = sys.argv[1:]
    chosen = [t for t in TESTS if not words or any(w in t.__name__ for w in words)]
    if not chosen:
        print(f"no {stage} test matches {words}; tests: {', '.join(t.__name__ for t in TESTS)}")
        sys.exit(2)
    for path in (IMAGE, cloud.FakeGrok.__init__.__globals__["FAKEGROK"], HOSTSIM):
        if not os.path.exists(path):
            print(f"{path} is missing: run tests/run.sh without SKIP_BUILD")
            sys.exit(2)
    started = time.time()
    if os.environ.get("PROVISION") or not os.path.exists(cloud.KV_CACHE):
        print(f"== WiFi provisioning by sound (once; cached in {cloud.KV_CACHE})", flush=True)
        try:
            cloud.provision(PORT_BASE + 19)
        except (Failure, FakeError) as e:
            print(f"FAILURE: provisioning: {e}")
            sys.exit(1)

    results = {}
    summary = open(os.path.join(EVIDENCE, f"{prefix}results.txt" if not words else f"{prefix}results_partial.txt"), "w")

    def say(text):
        print(text, flush=True)
        summary.write(text + "\n")
        summary.flush()
    say(f"{stage} tests, {time.strftime('%Y-%m-%d %H:%M:%S')}, image {IMAGE} of {image_time(IMAGE)}")
    for i, t in enumerate(TESTS):
        if t not in chosen: continue
        t0 = time.time()
        p = subprocess.run([sys.executable, script, "--one", t.__name__, str(PORT_BASE + i)],
                           capture_output=True, text=True)
        out, secs = (p.stdout + p.stderr).strip(), time.time() - t0
        indented = ("\n     " + out.replace("\n", "\n     ")) if out else ""
        if p.returncode == 0:
            results[t.__name__] = "pass"
            say(f"PASS {t.__name__} ({secs:.0f} s){indented}")
        elif p.returncode == 77:
            results[t.__name__] = "skip"
            say(f"SKIP {t.__name__} ({secs:.0f} s){indented}")
        else:
            results[t.__name__] = "fail"
            say(f"FAIL {t.__name__} ({secs:.0f} s){indented or f' exit status {p.returncode}'}")
    shutil.rmtree(os.path.join(CACHE, "flash"), ignore_errors=True)       # 16 MiB per test
    worst = suite_psram(prefix)
    if worst:
        say(f"\nlargest PSRAM use in any {stage} evidence log: {worst[0]} B (lowest `psram free (min)` {worst[1]} of {PSRAM_TOTAL}, in {worst[2]})")
    count = lambda what: sum(1 for v in results.values() if v == what)
    say(f"{count('pass')} passed, {count('fail')} failed, {count('skip')} skipped in {time.time() - started:.0f} s; "
        f"evidence in {EVIDENCE}/{prefix}*")
    sys.exit(1 if count("fail") else 0)


if __name__ == "__main__":
    main()
