#!/usr/bin/env python3
"""Captures the frames of the README demo: the real Core2 image in m5emu and the boards of
SCRIPTS in hostsim, each against its own fakegrok with the invented bots of chat_seed.json.

    python3 tools/reel/capture.py OUT [BOARD...]   # every board when none is named

OUT/<board id>/ gets every new picture as NNNNN.png, `frames.txt` (seconds, file) and
`marks.txt` (seconds, name): the moments the scenes of story.txt start at. All boards run
at once; the Core2 is timed in emulated seconds, the others in wall-clock seconds.
Needs what make.sh builds; ports from REEL_PORT (default 20700): the emulator at +0, the
Core2's fakegrok at +60..+62 (compiled into its image), the others' from +80, four apart.
"""
import concurrent.futures, os, shutil, subprocess, sys, threading, time

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(os.path.dirname(HERE))
BASE = int(os.environ.get("REEL_PORT", "20700"))
HOST_BIN = os.environ.get("REEL_HOST_BIN", os.path.join(ROOT, ".target/host/release"))
SEED = os.path.join(ROOT, "tools/hostsim/scripts/chat_seed.json")
CORE2 = "core2-v13"
# the boards hostsim runs, one per UI profile, and their scripts (after setup.txt)
SCRIPTS = {
    "epaper-1in54-v2": "epaper-1in54-v2.txt",
    "sp-box-1in28": "round.txt",
    "sticks3": "keys.txt",
    "bread-s3-oled64": "keys.txt",
}


class Recorder:
    """Pictures and marks of one device, numbered as they come."""
    def __init__(self, out, clock):
        self.dir, self.clock, self.last, self.n, self.t = out, clock, None, 0, 0.0
        shutil.rmtree(out, ignore_errors=True)
        os.makedirs(out)
        self.frames = open(os.path.join(out, "frames.txt"), "w")
        self.marks = open(os.path.join(out, "marks.txt"), "w")

    def picture(self, png, t=None):
        if png == self.last: return
        # (the emulated time is extrapolated between the emulator's reports: keep it monotonic)
        t = max(self.clock() if t is None else t, self.t)
        self.last, self.n, self.t = png, self.n + 1, t
        name = f"{self.n:05d}.png"
        with open(os.path.join(self.dir, name), "wb") as f: f.write(png)
        self.frames.write(f"{t:.3f} {name}\n")
        self.frames.flush()

    def mark(self, name):
        print(f"  {os.path.basename(self.dir)}: {name}", flush=True)
        self.marks.write(f"{self.clock():.3f} {name}\n")
        self.marks.flush()


def core2(out, signed_in=lambda: None):
    os.environ.setdefault("FAKEGROK_PORT", str(BASE + 60))
    os.environ.setdefault("EVIDENCE", os.path.join(out, "evidence"))
    os.environ.setdefault("STATION_CLOUD_IMAGE", os.path.join(ROOT, "firmware/target/firmware-reel.bin"))
    for name, exe in (("HOSTSIM", "hostsim"), ("FAKEGROK", "fakegrok"), ("SONIC_CLI", "examples/sonic_cli")):
        os.environ.setdefault(name, os.path.join(HOST_BIN, exe))
    sys.path.insert(0, os.path.join(ROOT, "tests"))
    import e2e_cloud as cloud
    import e2e_stage3 as s3
    from m5emu_harness import bmp_to_rgb, png_from_rgb

    if not os.path.exists(cloud.KV_CACHE): cloud.provision(BASE)       # WiFi by sound, once
    with s3.Lab("reel", BASE, prefix="") as lab:
        rig, fake, emu = lab.rig, lab.fake, lab.rig.emu
        rec = Recorder(os.path.join(out, CORE2), emu.emu_now)
        done = threading.Event()

        def grab():
            seen = -1
            while not done.is_set():
                if emu.frames != seen:
                    seen, t = emu.frames, emu.emu_now()
                    rec.picture(png_from_rgb(*bmp_to_rgb(emu.screenshot_bmp())), t)
                time.sleep(0.03)
        lab.seed_chats()
        lab.boot_signed_in()
        signed_in()
        rig.wait_text("New messages: 3", timeout=120)
        rig.settle(5)
        threading.Thread(target=grab, daemon=True).start()
        emu.sleep_emu(1.0)
        rec.mark("home")
        emu.sleep_emu(2.0)
        rec.mark("bots")
        rig.tap_text("New messages: 3")
        rig.wait_text("Found 4 sources", timeout=60)
        rig.settle(5)
        emu.sleep_emu(2.0)
        rec.mark("chat")
        rig.tap_text("Research")
        rig.wait_text("Dictate", timeout=60)
        rig.settle(5)
        emu.sleep_emu(2.0)

        # dictation: a sentence into the microphone, the recogniser's text, Send, the reply
        said = s3.make_wav(os.path.join(lab.dir, "said.wav"), 16000, "silence:300", "voice:1300:7", "silence:300")
        fake.ctl("stt-script", "Water the plants", check=True)
        mark = rig.mark()
        rec.mark("talk")
        rig.tap_text("Dictate")
        lab.wait(r"dictation: connected ahead", mark, timeout=60)
        emu.sleep_emu(0.5)
        rig.play(said)
        rig.wait_text("Send", timeout=120)
        rig.settle(5)
        emu.sleep_emu(1.0)
        fake.ctl("config", "reply_chunk_delay_ms=700", check=True)
        fake.post("chats/script", {"agent_id": "bot_research", "text": "Noted.\n\nFriday at nine.\n\nThat is all.",
                                   "preview_steps": 6, "delay_ms": 500})
        rec.mark("send")
        rig.tap_text("Send")
        rig.wait_text("That is all.", timeout=120)
        rig.settle(5)
        rec.mark("answered")
        emu.sleep_emu(2.0)

        # a call: the question, the bot's answer with its caption, hang up
        ask = s3.make_wav(os.path.join(lab.dir, "ask.wav"), 16000, "silence:800", "voice:900:3", "silence:600")
        fake.ctl("voice-script", '{"user_transcript":"What is the weather?","reply_transcript":"Sunny, plus five.","reply_ms":3000}', check=True)
        rec.mark("call")
        s3.start_call(lab)
        rig.settle(5)
        emu.sleep_emu(1.0)
        rec.mark("ask")
        mark = rig.mark()
        rig.play(ask)
        lab.wait(r"audio: playing at \d+ Hz", mark, timeout=60)
        rec.mark("speaking")
        lab.wait(r"audio: recording at 16000 Hz", mark, timeout=120)
        rig.wait_text("Listening", timeout=60)
        emu.sleep_emu(1.0)
        rec.mark("hangup")
        s3.hang_up(lab)
        rig.wait_text("Voice chat", timeout=60)
        rig.settle(5)
        emu.sleep_emu(2.0)
        rec.mark("end")
        done.set()


def hostsim(board, out):
    work = os.path.join(out, board + "-run")
    shutil.rmtree(work, ignore_errors=True)
    os.makedirs(work)
    script = os.path.join(work, "script.txt")
    with open(script, "w") as f:
        for part in ("setup.txt", SCRIPTS[board]): f.write(open(os.path.join(HERE, part)).read())
    t0 = time.time()
    rec = Recorder(os.path.join(out, board), lambda: time.time() - t0)
    p = BASE + 80 + 4 * list(SCRIPTS).index(board)
    fake = subprocess.Popen([os.path.join(HOST_BIN, "fakegrok"), "serve", "--bind", "127.0.0.1", "--public-host", "127.0.0.1",
                             "--https-port", str(p), "--http-port", str(p + 1), "--control-port", str(p + 2),
                             "--state-dir", os.path.join(ROOT, "tests/.fakegrok")],
                            stdout=open(os.path.join(work, "fakegrok.log"), "wb"), stderr=subprocess.STDOUT)
    try:
        time.sleep(1.0)
        env = dict(os.environ, PATH=HOST_BIN + os.pathsep + os.environ["PATH"],
                   FAKEGROK_CONTROL=f"http://127.0.0.1:{p + 2}", CHAT_SEED=SEED)
        frame = os.path.join(work, "frame.png")
        sim = subprocess.Popen([os.path.join(HOST_BIN, "hostsim"), "run", "--board", board,
                                "--script", script, "--out", work, "--frame", frame,
                                "--api", f"https://127.0.0.1:{p}", "--web", f"https://127.0.0.1:{p}",
                                "--ca", os.path.join(ROOT, "tests/.fakegrok/ca.pem"), "--time", f"127.0.0.1:{p + 1}", "--log"],
                               env=env, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE, text=True)
        log = open(os.path.join(work, "hostsim.log"), "w")

        def marks():
            for line in sim.stderr:
                if line.startswith("REEL "): rec.mark(line.split()[1])
                else: log.write(line)
            log.flush()
        reader = threading.Thread(target=marks, daemon=True)
        reader.start()
        while sim.poll() is None:
            try:
                with open(frame, "rb") as f: rec.picture(f.read())
            except FileNotFoundError:
                pass
            time.sleep(0.02)
        reader.join()
        if sim.returncode != 0: raise RuntimeError(f"{board}: hostsim failed ({sim.returncode}); see {work}/hostsim.log")
    finally:
        fake.terminate()
        fake.wait()


if __name__ == "__main__":
    if len(sys.argv) < 2: sys.exit(__doc__)
    out = os.path.abspath(sys.argv[1])
    which = sys.argv[2:] or [CORE2, *SCRIPTS]
    with concurrent.futures.ThreadPoolExecutor(len(SCRIPTS)) as pool:
        runs = []

        def others():
            runs.extend(pool.submit(hostsim, board, out) for board in which if board != CORE2)
        # the others start once the Core2 is signed in: every clock shows about the same time
        if CORE2 in which: core2(out, signed_in=others)
        else: others()
        for run in runs: run.result()
