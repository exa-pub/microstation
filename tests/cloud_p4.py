#!/usr/bin/env python3
"""The ESP32-P4 station in m5emu with its WiFi, an ESP32-C6 that runs Espressif's ESP-Hosted
slave on SDIO, against tools/fakegrok, once per C6 image given:

1. the C6 comes up: its start-up handshake, its RPC (version, WiFi, station mode, MAC);
2. WiFi from the console (`join`: the board has no audio for the setup by sound yet), an
   address by DHCP, the clock by plain HTTP;
3. sign-in: the code's URL logged, the login approved on the backend, the skill's question
   declined on the screen, the station signed in and registered as a computer (TLS through MbedTLS and the station's record layer);
4. the bot's commands on the station (`echo`, a file written and read back);
5. a chat: a bot's message reaches the station;
6. the C6 restarts on its own (m5emu's co-processor reset): the station finds the card lost,
   starts the C6 again, sets up its WiFi, reconnects, and the bot's commands work again.

    python3 tests/cloud_p4.py C6_IMAGE...             # build the image, then run each
    python3 tests/cloud_p4.py --no-build C6_IMAGE...  # the image built last time

C6 images: m5emu's co-processor firmware (its `firmware.toml` files: 1.4.7, 2.3.2, 2.12.3,
2.13.1, 3.0.10). Needs fakegrok (`tests/run.sh cloud` builds it), m5emu with tools/ci's patches
(`m5emu.sh`: the P4's RNG, the co-processor's reset) and the RISC-V GCC (CONTRIBUTING.md). hostsim reads the screen
($HOSTSIM, `tests/run.sh` builds it). Real time (the network is
the host's): about two minutes per image. Evidence: tests/evidence/cloud_p4/<image>/.
"""
import json, os, re, subprocess, sys, time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
sys.path.insert(0, os.path.join(ROOT, "tests", "harness"))
sys.path.insert(0, os.path.join(ROOT, "tools", "boarddesc"))
os.environ.setdefault("FAKEGROK", os.path.join(ROOT, ".target", "host", "release", "fakegrok"))
os.environ.setdefault("FAKEGROK_STATE_DIR", os.path.join(ROOT, "tests", ".fakegrok"))
import m5emu  # noqa: E402
os.environ.setdefault("M5EMU", m5emu.m5emu_path())
from fakegrok import FakeGrok  # noqa: E402
from m5emu_harness import Emu  # noqa: E402

BOARD = "p4-func-ev-v16"
DEVICE = m5emu.board(BOARD)["board"]["m5emu"]
OUT = os.path.join(ROOT, ".target", "cloud-p4")
IMAGE = os.path.join(OUT, f"{BOARD}.bin")
EVIDENCE = os.path.join(ROOT, "tests", "evidence", "cloud_p4")
HOST = os.environ.get("STATION_TEST_HOST", "172.17.0.1")
PORT = int(os.environ.get("FAKEGROK_PORT", "18160"))
SEED = os.path.join(ROOT, "tools", "hostsim", "scripts", "chat_seed.json")
AP_SSID, AP_PASSWORD = "M5EMU", "m5emu-wifi"   # m5emu's test access point
# the end of a log line (after the colour reset): a value captured in front of it is complete
EOL = r"(?:\x1b\[[0-9;]*m)*\r?\n"
C6_LINE = re.compile(rb"\[uart0\][^\n]*\n")
HOSTSIM = os.environ.get("HOSTSIM", os.path.join(ROOT, ".target", "host", "release", "hostsim"))


def build():
    """The cloud configuration of tests/run.sh (backend, login page and time from fakegrok),
    with the console's probes and WiFi credentials."""
    state = os.environ["FAKEGROK_STATE_DIR"]
    os.makedirs(OUT, exist_ok=True)
    if not os.path.exists(os.path.join(state, "ca.pem")):
        subprocess.run([os.environ["FAKEGROK"], "ca", "--state-dir", state], check=True, stdout=subprocess.DEVNULL)
    env = dict(os.environ, OUT=IMAGE,
               STATION_API_BASE=f"https://{HOST}:{PORT}", STATION_WEB_BASE=f"https://{HOST}:{PORT}",
               STATION_TEST_CA=os.path.join(state, "ca.pem"), STATION_TIME_HOST=HOST,
               STATION_TIME_PORT=str(PORT + 1), STATION_TIME_PATH="/", STATION_UPDATE_URL="off",
               STATION_BUILD_URL="off", STATION_DIM="off")
    # (the P4's target directory of tests/boards.py: the same dependencies)
    env.setdefault("CARGO_TARGET_DIR", os.path.join(ROOT, ".target", "boards", "fw-esp32p4"))
    subprocess.run([os.path.join(ROOT, "firmware", "build.sh"), BOARD, "--features", "console-probe,console-join"],
                   env=env, check=True, stdout=subprocess.DEVNULL)


class Failure(Exception):
    pass


def plain(b):
    return re.sub(r"\x1b\[[0-9;]*m", "", b if isinstance(b, str) else b.decode(errors="replace"))


def run(c6, errs, notes):
    name = os.path.splitext(os.path.basename(c6))[0]
    d = os.path.join(EVIDENCE, name)
    os.makedirs(d, exist_ok=True)
    t0 = time.time()
    with FakeGrok(d) as fake, Emu([IMAGE], device=DEVICE, args=["--coprocessor", c6, "--seed", "1"],
                                  log_path=os.path.join(d, "uart0.log")) as emu:
        pos = 0
        # three bots with their chats (the simulator's), there before the station connects
        now = int(time.time())
        with open(SEED) as f:
            seed = f.read().replace("@JUST_NOW@", f"{now - 600}000").replace("@DAY_AGO@", f"{now - 86400}000")
        fake.post("chats/seed", json.loads(seed))

        def station_log():
            # (the C6's console lines come in whole, in the middle of the P4's: left out)
            return C6_LINE.sub(b"", bytes(emu.uart))

        def wait(pattern, timeout=180):
            nonlocal pos
            rx, end = re.compile(pattern.encode()), time.time() + timeout
            while True:
                m = rx.search(station_log(), pos)
                if m:
                    pos = m.end()
                    return m
                if time.time() > end:
                    raise Failure(f"{name}: no {pattern!r} in {timeout} s; tail:\n{plain(station_log()[-2500:])}")
                time.sleep(0.1)

        def text(m, k):
            return plain(m.group(k))

        def tap_text(label, timeout=120):
            peek, end = os.path.join(d, ".peek.png"), time.time() + timeout
            while True:
                emu.screenshot_png(peek)
                hit = subprocess.run([HOSTSIM, "find-text", peek, label], capture_output=True, text=True).stdout.split()
                if len(hit) >= 4:
                    x, y, w, h = map(int, hit[:4])
                    emu.tap(x + w // 2, y + h // 2)
                    return
                if time.time() > end:
                    raise Failure(f"{name}: {label!r} not on the screen in {timeout} s")
                time.sleep(0.5)

        try:
            m = wait(r"esphost: (slave chip .*?)" + EOL)
            notes.append(f"{name}: {text(m, 1)}")
            m = wait(r"wifi: co-processor up, MAC ([0-9a-f:]+)")
            # WiFi from the console
            emu.serial(f"join {AP_SSID}")
            wait(r"send the password as the next line")
            emu.serial(AP_PASSWORD)
            m = wait(r'wifi: connected ssid="M5EMU" ip=([\d.]+)')
            notes.append(f"{name}: WiFi up, address {text(m, 1)}")
            wait(r"time: ", timeout=120)
            # sign-in
            url = text(wait(r"signin: code ready: ([^\s\x1b]+)" + EOL, timeout=240), 1)
            pending = [l for l in fake.get("logins") if l["state"] == "pending"]
            if len(pending) != 1 or pending[0]["uuid"] not in url:
                raise Failure(f"{name}: the backend's pending logins {pending} do not match {url}")
            fake.approve(pending[0]["short_code"])
            wait(r"cloud: signed in", timeout=240)
            signed = pos
            wait(r"ui: route Skill", timeout=120)
            tap_text("Not now")
            wait(r"skill: declined", timeout=120)
            pos = signed                                # (online before or after the answer)
            wait(r"cloud: online as a computer", timeout=240)
            fake.wait_online()
            fake.approved = True
            # the bot's commands
            out = fake.ok("echo hello from the P4")
            if out.strip() != "hello from the P4":
                errs.append(f"{name}: echo: {out!r}")
            out = fake.ok("cat > /home/p4.txt <<'EOF'\nover ESP-Hosted\nEOF\ncat /home/p4.txt")
            if out != "over ESP-Hosted\n":
                errs.append(f"{name}: a file written and read back: {out!r}")
            # a chat: a bot writes, the message reaches the station through its transcript watch
            fake.ctl("say", "bot_home", "The door is open", check=True)
            m = wait(r"(chat: new message from bot \S+)" + EOL, timeout=120)
            notes.append(f"{name}: {text(m, 1)}")
            # the C6 restarts on its own: the station notices, starts it again and reconnects
            t1 = emu.emu_time()
            emu.command(t="coprocessor", action="reset")
            wait(r"esphost: the card[^\n]*the co-processor restarted", timeout=180)
            wait(r"wifi: the co-processor restarted: setting it up again", timeout=180)
            m = wait(r'wifi: connected ssid="M5EMU" ip=([\d.]+)', timeout=240)
            wait(r"cloud: online as a computer", timeout=240)
            notes.append(f"{name}: after the C6's reset, online again in {emu.emu_time() - t1:.1f} emulated s")
            out = fake.ok("echo after the restart")
            if out.strip() != "after the restart":
                errs.append(f"{name}: echo after the C6's restart: {out!r}")
            emu.serial("mem")
            time.sleep(2)
        finally:
            with open(os.path.join(d, "station.log"), "wb") as f:
                f.write(station_log())
        notes.append(f"{name}: done in {time.time() - t0:.0f} s")


def main():
    args = [a for a in sys.argv[1:] if not a.startswith("--")]
    if not args:
        sys.exit(__doc__)
    if "--no-build" not in sys.argv:
        build()
    errs, notes = [], []
    for c6 in args:
        try:
            run(c6, errs, notes)
        except Failure as e:
            errs.append(str(e))
    os.makedirs(EVIDENCE, exist_ok=True)
    with open(os.path.join(EVIDENCE, "result.txt"), "w") as f:
        f.write("\n".join(["FAIL " + e for e in errs] + notes) + "\n")
    print("\n".join(notes))
    if errs:
        print("\n".join("FAIL " + e for e in errs))
        sys.exit(1)
    print("cloud_p4: ok")


if __name__ == "__main__":
    main()
