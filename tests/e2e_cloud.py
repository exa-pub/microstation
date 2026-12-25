#!/usr/bin/env python3
"""End-to-end tests of stage 2: sign-in, the skill, and the station as the bot's remote computer.

The real firmware image (built against the fake backend, `tests/run.sh cloud`) runs in m5emu;
`tools/fakegrok` plays the backend, the login page and the bot. Each test has its own emulator
and its own freshly started fakegrok; because the backend address is compiled into the image,
the tests run one after another. WiFi is provisioned once (by sound, on this image) and the
settings partition is cached in tests/.cache/.

Evidence: tests/evidence/cloud_<test>/ (numbered screenshots, uart0.log, fakegrok.log,
fakegrok_requests.txt, measurement files).
"""
import hashlib, json, math, os, random, re, shutil, struct, subprocess, sys, threading, time, wave

sys.path.insert(0, os.path.join(os.path.dirname(os.path.abspath(__file__)), "harness"))
from station import (AP_PASSWORD, EVIDENCE, ROOT, Failure, Rig, evidence_dir, hostsim, plain, png_to_rgb,
                     rgb565_key, tone_level)
from fakegrok import FakeError, FakeGrok

import board
# the board's image, its flash and partitions ($STATION_BOARD, tests/harness/board.py)
from board import APP_OFF, APP_SLOT, CLOUD_IMAGE, FLASH_SIZE, KV_LEN, KV_OFF
CACHE = os.path.join(ROOT, "tests/.cache")
KV_CACHE = os.path.join(CACHE, "wifi-kv.bin" if board.ID == "core2-v13" else f"wifi-kv-{board.SHARED + '.' if board.SHARED else ''}{board.ID}.bin")
# what the image maps: the ESP32 4 MiB, the other chips the board's PSRAM; a test image can be
# built to take less (STATION_PSRAM_LIMIT; the first real board mapped 2 MiB)
PSRAM_TOTAL = int(os.environ.get("STATION_PSRAM_LIMIT") or (4 if board.SOC == "esp32" else board.DESC["chip"].get("psram_mb", 0)) * 1024 * 1024)
PORT_BASE = 18120

# the end of a log line (after the colour reset): a value captured in front of it is complete
EOL = r"(?:\x1b\[[0-9;]*m)*\r?\n"
FAKE_ACCOUNT = "station@example.invalid"        # the fake's one account (tools/fakegrok/src/config.rs)

TESTS = []
OPT_IN = set()                               # tests that run only when named


def test(fn):
    TESTS.append(fn)
    return fn


def opt_in(fn):
    OPT_IN.add(fn.__name__)
    return test(fn)


class Skip(Exception):
    """The test cannot run here; the text says exactly why."""


# ------------------------------------------------------------------------------------------
# WiFi provisioning and flash images

def provision(port):
    """The WiFi-by-sound setup, once, on the cloud image: keep the settings partition."""
    name = "cloud_provision"
    d = evidence_dir(name)
    with FakeGrok(d) as fake, Rig(name, port, image=CLOUD_IMAGE, wipe=False) as rig:
        url = rig.open_sonic()
        rig.say(url, AP_PASSWORD)
        rig.wait_log(r"wifi: network saved", timeout=180)
        rig.wait_log(r"signin: code ready", timeout=180)       # well after the settings were written
        rig.shot("provisioned")
        flash = rig.emu.download("flash")
        rig.check_health()
    os.makedirs(CACHE, exist_ok=True)
    with open(KV_CACHE, "wb") as f: f.write(flash[KV_OFF:KV_OFF + KV_LEN])


def fresh_flash(name, image=None):
    """A flash image for one test: the cloud image (or another image built for the same
    backend) with the provisioned settings partition (saved WiFi network, nothing else of
    interest) and an empty data partition."""
    image = image or CLOUD_IMAGE
    with open(image, "rb") as f: img = bytearray(f.read())
    if len(img) != FLASH_SIZE: raise Failure(f"{image}: {len(img)} bytes, expected a merged image of the whole flash ({FLASH_SIZE >> 20} MiB)")
    with open(KV_CACHE, "rb") as f: kv = f.read()
    img[KV_OFF:KV_OFF + KV_LEN] = kv
    os.makedirs(os.path.join(CACHE, "flash"), exist_ok=True)
    path = os.path.join(CACHE, "flash", name + ".bin")
    with open(path, "wb") as f: f.write(img)
    return path


# ------------------------------------------------------------------------------------------
# One station and its backend

class Lab:
    """A freshly started fakegrok and one emulated station that has WiFi but no account."""
    def __init__(self, name, port, settings=(), strict=True, prefix="cloud_", image=None, fake_http_port=None):
        """`prefix` names the suite in the evidence directory; `image`: another firmware image
        than the cloud image (built for the same backend address); `fake_http_port`: the fake's
        plain-HTTP port when the test itself serves the time at the usual one."""
        self.name = prefix + name
        self.port = port
        self.image = image or CLOUD_IMAGE
        self.dir = evidence_dir(self.name)
        self.fake = FakeGrok(self.dir, settings, strict=strict, http_port=fake_http_port)
        try:
            self.flash = fresh_flash(self.name, self.image)
            self.rig = Rig(self.name, port, flash=self.flash, wipe=False)
        except BaseException:
            self.fake.close()
            raise
        self.reboots = 0
        self.notes = {}
        self.findings = []

    def __enter__(self): return self

    def __exit__(self, kind, exc, tb):
        try:
            if kind is not None and not issubclass(kind, Skip):
                try: self.rig.shot("at_failure")
                except Exception: pass
        finally:
            try: self.rig.close()
            finally: self.fake.close()

    # ---------------------------------------------------------------- small things
    def note(self, file, text):
        """Append a line to a measurements file of this test."""
        with open(os.path.join(self.dir, file), "a") as f: f.write(text.rstrip("\n") + "\n")

    def finding(self, text):
        """Something the station does wrong that need not stop the test: the test goes on (the
        later checks and measurements are still worth having) and fails at its end."""
        self.findings.append(text)
        self.note("findings.txt", text)

    def wait(self, pattern, since, timeout=180):
        return self.rig.wait_log(pattern, timeout=timeout, since=since)

    def poll(self, what, fn, timeout=120, every=0.2):
        """Wait until fn() is truthy (wall-clock time-out); returns its value."""
        end = time.time() + timeout
        while True:
            v = fn()
            if v: return v
            if time.time() > end: raise Failure(f"[{self.name}] {what}: not within {timeout} s")
            time.sleep(every)

    def emu_s(self): return self.rig.emu.emu_time()

    # ---------------------------------------------------------------- sign-in
    def sign_in_screen(self, since=0, label="signin"):
        """The sign-in screen with a code: -> (login URL, short code). The QR code on the screen
        is decoded from the screenshot and must be the URL the firmware logged; the code the
        backend issued must be readable on the screen."""
        rig = self.rig
        m = self.wait(r"signin: code ready: ([^\s\x1b]+)" + EOL, since, timeout=240)
        url = plain(m.group(1))

        def qr():
            out = hostsim("qr", rig._peek())
            return out.stdout.strip() if out.returncode == 0 else None
        seen = self.poll("a QR code on the sign-in screen", qr, timeout=120)
        if seen != url: raise Failure(f"[{self.name}] the QR code says {seen!r}, the log says {url!r}")
        pending = [l for l in self.fake.get("logins") if l["state"] == "pending"]
        if len(pending) != 1: raise Failure(f"[{self.name}] expected one pending login, the backend has {pending}")
        code = pending[0]["short_code"]
        if pending[0]["uuid"] not in url: raise Failure(f"[{self.name}] the URL does not carry the login's uuid: {url}")
        shot = rig.shot(label)
        if rig.read_qr(shot) != url: raise Failure(f"[{self.name}] the QR code changed under the screenshot")
        for part in re.split(r"[-\s]+", code):                 # shown in groups, one per line
            if not rig.find_text(part, shot): raise Failure(f"[{self.name}] the code {code!r} is not on the screen ({part!r} missing, {shot})")
        # (a round glass has no room for the title beside the code)
        if not board.ROUND and not rig.find_text("Grok sign-in", shot): raise Failure(f"[{self.name}] the sign-in title is missing ({shot})")
        self.note("signin.txt", f"{label}: code {code}  QR/log URL {url}")
        return url, code

    def approve(self, code, since):
        """The user approves the login in the browser: -> the account the station is signed in to
        (the fake's one account: the log says that the station signed in, not as whom)."""
        self.fake.approve(code)
        self.wait(r"cloud: signed in" + EOL, since, timeout=240)
        account = FAKE_ACCOUNT
        # the confirmation is on the screen for 1.5 emulated seconds: catch it if we can
        end = time.time() + 6
        while time.time() < end:
            if self.rig.sees("Signed in"):
                self.rig.shot("signed_in")
                self.notes["signed_in_seen"] = True
                break
        return account

    def answer_skill(self, yes, since):
        """The question after the first sign-in; ends on the home screen."""
        rig = self.rig
        self.wait(r"ui: route Skill", since, timeout=120)
        rig.wait_text("Yes", timeout=60)
        rig.wait_text("Not now", timeout=20)
        rig.settle(5)
        rig.shot("skill_question")
        mark = rig.mark()
        rig.tap_text("Yes" if yes else "Not now")
        if yes:
            m = self.wait(r"skill: (microstation-[0-9a-f]{4}) v\d+ on (\d+) bot\(s\)", mark, timeout=240)
            self.notes["skill"] = (plain(m.group(1)), int(m.group(2)))
        else:
            self.wait(r"skill: declined", mark, timeout=120)
        self.wait(r"ui: route Home", mark, timeout=120)

    def sign_in(self, skill=False, since=0):
        """From boot (or from the sign-in screen after a sign-out) to the home screen."""
        url, code = self.sign_in_screen(since)
        account = self.approve(code, since)
        self.answer_skill(skill, since)
        return url, code, account

    def online(self, since=0):
        """The station is on the home screen and registered as a computer: -> machine id."""
        self.wait(r"cloud: online as a computer", since, timeout=240)
        return self.fake.wait_online()

    def boot_signed_in(self, skill=False):
        """The usual start of a test: sign in, decline (or accept) the skill, come online.
        Requests are sent as approved by the user from here on."""
        self.rig.wait_log(r"station: settings loaded: .* saved networks 1", timeout=180)
        self.sign_in(skill)
        machine = self.online()
        self.fake.approved = True
        return machine

    # ---------------------------------------------------------------- the device's screens
    def open_settings(self):
        """Home -> Settings (key C on the Core2)."""
        mark = self.rig.mark()
        self.rig.key("C")
        self.wait(r"ui: route Settings", mark, timeout=60)
        self.rig.wait_text("Brightness", timeout=60)
        self.rig.settle(5)

    def in_settings(self):
        """The Settings list is on the screen (its title is; the rows may be scrolled anywhere)."""
        return any(y < 30 for _, y, _, _ in self.rig.find_text("Settings"))

    def back_home(self):
        mark = self.rig.mark()
        for _ in range(4):
            self.rig.key("A")
            try:
                self.wait(r"ui: route Home", mark, timeout=10)
                self.rig.settle(5)
                return
            except Failure:
                pass
        raise Failure(f"[{self.name}] key A does not lead back to the home screen")

    def tap_last(self, text):
        """Tap the button of a dialog whose label is also elsewhere on the screen (the row behind)."""
        hits = self.rig.wait_text(text, timeout=60)
        x, y, w, h = hits[-1]
        self.rig.emu.tap(x + w // 2, y + h // 2)

    def set_bot_access(self, option, mode):
        """Settings -> Bot access -> the option with this label; waits until the backend knows."""
        rig = self.rig
        if not self.in_settings(): self.open_settings()
        rig.scroll_to_text("Bot access")
        rig.tap_text("Bot access")
        rig.wait_text("How should the station", timeout=60)
        rig.settle(5)
        rig.shot(f"bot_access_dialog_{mode}")
        self.tap_last(option)
        self.poll(f"the backend to learn that Bot access is {mode!r}",
                  lambda: self.fake.computer().get("permission") == mode, timeout=120)
        rig.wait_no_text("How should the station", timeout=30)
        rig.settle(5)
        shot = rig.shot(f"bot_access_{mode}")
        row = rig.find_text("Bot access", shot)
        expect(row and any(abs(y - row[0][1]) < 12 for _, y, _, _ in rig.find_text(option, shot)),
               f"[{self.name}] the Bot access row does not say {option!r} ({shot})")

    # ---------------------------------------------------------------- reboots
    def reset(self):
        """The reset button: same emulator, flash kept. Returns the log mark of the new boot."""
        mark = self.rig.mark()
        self.rig.emu.reset()
        self.reboots += 1
        self.wait(r"station: settings loaded: .* saved networks 1", mark, timeout=180)
        return mark

    def power_cycle(self):
        """A new emulator process on the flash contents of this one (logs of the first are kept
        as uart0_before_power_cycle.log / emu_before_power_cycle.log)."""
        flash = self.rig.emu.download("flash", timeout=60)
        self.rig.check_health(reboots=self.reboots)
        shots = self.rig.shots
        self.rig.close()
        for f in ("uart0.log", "emu.log"):
            os.replace(os.path.join(self.dir, f), os.path.join(self.dir, f.replace(".log", "_before_power_cycle.log")))
        with open(self.flash, "wb") as f: f.write(flash)
        self.rig = Rig(self.name, self.port, flash=self.flash, wipe=False, shots=shots)
        self.reboots = 0
        self.rig.wait_log(r"station: settings loaded: .* saved networks 1", timeout=180)

    # ---------------------------------------------------------------- the end of every test
    def finish(self, panics=0):
        """No protocol rule broken (`ctl violations --fail`), no panic, no unexpected reset."""
        self.fake.assert_clean()
        st = self.rig.check_health(reboots=self.reboots, panics=panics)
        self.rig.expect_no_log(r"ERROR \(\d+\)")
        if self.findings: raise Failure(f"[{self.name}] " + "\n".join(self.findings))
        return st


def expect(cond, message):
    if not cond: raise Failure(message)


def sha256(data): return hashlib.sha256(data).hexdigest()


def skills_by_bot(fake):
    """What the backend stores, as `ctl` shows it: {agent id: [skill, …]} and the RPC counters."""
    out = json.loads(fake.ctl("get", "/control/skills", check=True).stdout)
    return out.get("skills", {}), out.get("calls", {})


def mem_console(rig, since=None):
    """The firmware's `mem` console command: (internal free, min, psram free, min)."""
    mark = rig.mark() if since is None else since
    rig.emu.serial("mem")
    m = rig.wait_log(r"MEM console\s+internal free\s+(\d+) \(min\s+(\d+)\)\s+psram free\s+(\d+) \(min\s+(\d+)\)", timeout=120, since=mark)
    return tuple(int(m.group(i)) for i in range(1, 5))


def mem_text(h): return f"internal free {h[0]:6} (min {h[1]:6})  psram free {h[2]:7} (min {h[3]:7})"


STACK_RX = r"STACK main used (\d+) of (\d+) B, core 1 used (\d+) of (\d+) B"


def stack_after(lab, since, timeout=240):
    """The first STACK heartbeat after `since`: (main used, main size, core 1 used, core 1 size).
    The numbers are high-water marks; the heartbeat comes every 20 emulated seconds."""
    m = lab.wait(STACK_RX, since, timeout=timeout)
    return tuple(int(m.group(i)) for i in range(1, 5))


class Frames:
    """Samples the emulator's own screenshots while something runs: every distinct picture the
    panel showed, in RGB565 terms."""
    def __init__(self, rig):
        self.rig, self.seen, self.stop = rig, {}, False
        self.thread = threading.Thread(target=self._run, daemon=True)

    def _run(self):
        while not self.stop:
            try: bmp = self.rig.emu.screenshot_bmp()
            except OSError: break
            if bmp not in self.seen: self.seen[bmp] = len(self.seen)
            time.sleep(0.03)

    def __enter__(self):
        self.seen[self.rig.emu.screenshot_bmp()] = 0
        self.thread.start()
        return self

    def __exit__(self, *a):
        time.sleep(0.3)
        self.stop = True
        self.thread.join(10)

    def keys(self):
        from m5emu_harness import bmp_to_rgb
        return [rgb565_key(bmp_to_rgb(b)[2]) for b in self.seen]


# ------------------------------------------------------------------------------------------ (a)
@test
def test_a_sign_in_skill_sign_out(port):
    """Boot -> sign-in screen (QR = logged URL, code on the screen) -> approved -> skill: Yes ->
    stored on the backend -> home, online. Then Settings -> Account -> sign out: the skill is
    gone, a new code appears, signing in again works."""
    with Lab("a_sign_in", port) as lab:
        rig, fake = lab.rig, lab.fake
        rig.wait_log(r"station: settings loaded: .* saved networks 1", timeout=180)
        rig.wait_log(r'wifi: connected ssid="M5EMU"', timeout=180)
        rig.wait_log(r"ui: route SignIn", timeout=120)
        rig.expect_no_log(r"phase WifiSetup|sonic: session")
        url1, code1 = lab.sign_in_screen()
        expect(re.fullmatch(rf"{re.escape(fake.api_base)}/\S+", url1), f"the login URL is not on the backend's website: {url1}")
        account = lab.approve(code1, 0)
        rig.expect_no_log(re.escape(account))              # who signed in is not in the serial log
        lab.answer_skill(True, 0)
        rig.settle(5)
        rig.shot("home")
        name, count = lab.notes["skill"]

        # what the backend stores, as ctl shows it
        skills, calls = skills_by_bot(fake)
        bots = [a["agent_id"] for a in json.loads(fake.ctl("agents", check=True).stdout)]
        expect(skills and count == len(skills), f"skill on {count} bot(s) says the log, the backend has {list(skills)}")
        for bot, items in skills.items():
            expect(bot in bots, f"skill on an unknown bot {bot}")
            expect(len(items) == 1, f"{bot}: {len(items)} skills")
            s = items[0]
            expect(s["name"] == name and re.fullmatch(r"microstation-[0-9a-f]{4}", s["name"]), f"skill name {s['name']!r} (log: {name})")
            expect("help" in s["content"] and "/README.md" in s["content"], f"the skill text lacks help or /README.md:\n{s['content'][:600]}")
            expect(s.get("description"), "the skill has no description")
        with open(os.path.join(lab.dir, "skill.md"), "w") as f: f.write(next(iter(skills.values()))[0]["content"])
        machine = lab.online()
        expect(name == "microstation-" + machine[:4], f"skill {name} is not named after machine {machine}")
        label = fake.computer()["label"]
        expect(machine[:4] in label, f"computer label {label!r}")
        lab.note("signin.txt", f"account {account}; skill {name} on {count} bot(s); machine {machine}; label {label}")

        # Settings shows the account and the skill
        lab.open_settings()
        s1 = rig.shot("settings")
        expect(rig.find_text("Account", s1) and rig.find_text(account[:12], s1), f"the Account row does not name {account} ({s1})")
        rig.scroll_to_text("Bot skill")
        rig.settle(5)
        s2 = rig.shot("settings_skill")
        expect(rig.find_text("Installed", s2) and not rig.find_text("Not installed", s2), f"the Bot skill row does not say Installed ({s2})")
        lab.back_home()

        # (e) sign out
        lab.open_settings()
        rig.scroll_to_text("Account", up=True)       # the list remembers where it was
        rig.tap_text("Account")
        rig.wait_text("Signed in as", timeout=60)
        rig.settle(5)
        s3 = rig.shot("account")
        expect(rig.find_text(account, s3), f"the Account page does not name {account} ({s3})")
        rig.tap_text("Sign out")
        rig.wait_text("Cancel", timeout=60)                # the confirmation
        rig.settle(5)
        rig.shot("sign_out_confirm")
        mark = rig.mark()
        lab.tap_last("Sign out")
        lab.wait(r"cloud: signed out", mark, timeout=240)
        skills, calls = skills_by_bot(fake)
        expect(not any(skills.values()), f"the skill is still on the backend after the sign-out: {skills}")
        expect(calls.get("remove", 0) >= count, f"skill removals: {calls}")
        lab.poll("the computer to go offline", lambda: not fake.computer().get("online"), timeout=120)
        lab.wait(r"ui: route SignIn", mark, timeout=120)
        url2, code2 = lab.sign_in_screen(mark, label="signin_again")
        expect(url2 != url1 and code2 != code1, "the second sign-in must use a new code")
        lab.approve(code2, mark)
        lab.answer_skill(False, mark)          # a new sign-in: the question is asked again
        expect(lab.online(mark) == machine, "the station registered as another computer after signing in again")
        skills, _ = skills_by_bot(fake)
        expect(not any(skills.values()), f"'Not now' after the second sign-in, yet: {skills}")
        code, out, err = fake.exec("echo again", approve=True)
        expect((code, out) == (0, "again\n"), f"echo after the second sign-in: {code} {out!r} {err!r}")
        logins = fake.get("logins")
        expect(len(logins) == 2, f"{len(logins)} logins on the backend, expected 2")
        lab.finish()


# ------------------------------------------------------------------------------------------ (a2)
@test
def test_b_skill_not_now(port):
    """Sign in, answer "Not now": nothing is stored, no skill RPC is made, and the question is
    not asked again after a reboot."""
    with Lab("b_skill_not_now", port) as lab:
        rig, fake = lab.rig, lab.fake
        machine = lab.boot_signed_in(skill=False)
        skills, calls = skills_by_bot(fake)
        expect(not any(skills.values()), f"skills stored after 'Not now': {skills}")
        expect(not any(calls.values()), f"skill RPCs after 'Not now': {calls}")
        expect(not fake.get("chats/sent"), "the station wrote into a chat")
        lab.open_settings()
        rig.scroll_to_text("Bot skill")
        rig.settle(5)
        s = rig.shot("settings_skill")
        expect(rig.find_text("Not installed", s), f"the Bot skill row does not say 'Not installed' ({s})")
        # after a reset: signed in, not asked again
        mark = lab.reset()
        lab.wait(r"cloud: signed in", mark, timeout=240)
        lab.wait(r"ui: route Home", mark, timeout=120)
        expect(lab.online(mark) == machine, "another machine id after the reset")
        text = rig.log_plain(mark)
        expect("ui: route Skill" not in text and "ui: route SignIn" not in text, "asked again after the reset")
        code, out, _ = fake.exec("echo back")
        expect((code, out) == (0, "back\n"), f"echo after the reset: {code} {out!r}")
        skills, calls = skills_by_bot(fake)
        expect(not any(skills.values()) and not any(calls.values()), f"skill activity after the reset: {skills} {calls}")
        expect(len(fake.get("logins")) == 1, "more than one login")
        rig.settle(5)
        rig.shot("home_after_reset")
        lab.finish()


# ------------------------------------------------------------------------------------------ (b)
@test
def test_c_remote_computer(port):
    """The station as the bot's computer: the file tree, help, a heredoc write read back, the
    screen as a PNG (pixel-identical to the emulator's picture), taps and keys through the
    shell, cancelling a running command; heap and stack numbers on the way."""
    with Lab("c_remote_computer", port) as lab:
        rig, fake = lab.rig, lab.fake
        machine = lab.boot_signed_in()
        hello = fake.computer()["hello"]
        expect(hello.get("local_root") == "/", f"hello: {hello}")
        connected = mem_console(rig)
        with open(CLOUD_IMAGE, "rb") as f: app = len(f.read()[APP_OFF:APP_OFF + APP_SLOT].rstrip(b"\xff"))
        lab.note("measurements.txt", f"application image: {app} bytes ({100 * app / APP_SLOT:.1f} % of the {APP_SLOT // 1024 // 1024} MB slot)")
        lab.note("measurements.txt", f"MEM console, signed in and connected (idle)      {mem_text(connected)}")
        base_stack = stack_after(lab, 0)

        # the tree
        code, ls, err = fake.exec("ls -la /")
        expect(code == 0, f"ls -la /: exit {code}: {err}")
        for entry in ("README.md", "API.md", "tmp", "dev", "proc", "home", "apps"):
            expect(re.search(rf"\b{re.escape(entry)}\b", ls), f"{entry} is not in `ls -la /`:\n{ls}")
        readme = fake.ok("cat /README.md")
        expect(len(readme) > 500 and "help" in readme, f"/README.md: {len(readme)} bytes")
        helptext = fake.ok("help")
        for cmd in ("screenshot", "tap", "key", "ls", "cat", "grep", "sort", "df"):
            expect(re.search(rf"\b{cmd}\b", helptext), f"`help` does not list {cmd}:\n{helptext}")
        with open(os.path.join(lab.dir, "shell.txt"), "w") as f:
            f.write(f"$ ls -la /\n{ls}\n$ help\n{helptext}\n")
        code, _, err = fake.exec("nosuchcommand")
        expect(code == 127, f"an unknown command: exit {code} {err!r}")

        # a heredoc write on the flash filesystem, read back with a Read request
        out = fake.ok("cat > /home/note.txt <<'EOF'\nline one\nline two\nEOF\nwc -l /home/note.txt")
        expect(out.split()[0] == "2", f"wc -l of the heredoc file: {out!r}")
        expect(fake.read("/home/note.txt") == "line one\nline two\n", "the Read request does not return the heredoc file")
        p = fake.ctl("ls", "/home")
        expect("note.txt" in p.stdout or p.returncode != 0, f"ctl ls /home: {p.stdout[:300]}")

        # deliberately nested, then a pipeline: stack high-water marks from the heartbeat
        mark = rig.mark()
        out = fake.ok("if true; then if true; then $(echo echo) $(echo nested); fi; fi")
        expect(out == "nested\n", f"nested command: {out!r}")
        nested_done = rig.mark()

        # the screen: `screenshot`, and the device node through a Download
        helpshot = fake.ok("help screenshot")
        expect("screenshot" in helpshot and ".png" in helpshot, f"help screenshot: {helpshot!r}")
        rig.settle(5)
        with Frames(rig) as frames:
            out = fake.ok("sleep 2; screenshot /tmp/s.png; sleep 1")
        expect("/tmp/s.png" in out, f"screenshot: {out!r}")
        r, png = fake.download("/tmp/s.png")
        fake.ok("rm /tmp/s.png")
        expect(not r.get("error") and png[:4] == b"\x89PNG", f"download of /tmp/s.png: {r.get('error')}")
        with open(os.path.join(lab.dir, "device_screenshot.png"), "wb") as f: f.write(png)
        w, h, rgb = png_to_rgb(png)
        keys = frames.keys()
        expect((w, h) == (320, 240), f"screenshot is {w}x{h}")
        expect(rgb565_key(rgb) in keys, f"`screenshot` is not pixel-identical (RGB565) to any of the {len(keys)} pictures "
               f"the emulator showed while the command ran ({lab.dir}/device_screenshot.png)")
        expect(keys.index(rgb565_key(rgb)) != 0, "the screenshot shows the screen before the command (no activity banner)")
        rig.settle(8)
        with Frames(rig) as frames:
            r, png = fake.download("/dev/screen.png")
        expect(not r.get("error") and png[:4] == b"\x89PNG", f"download of /dev/screen.png: {r.get('error')}")
        with open(os.path.join(lab.dir, "dev_screen.png"), "wb") as f: f.write(png)
        w, h, rgb = png_to_rgb(png)
        keys = frames.keys()
        expect((w, h) == (320, 240) and rgb565_key(rgb) in keys,
               f"/dev/screen.png ({w}x{h}) is not pixel-identical (RGB565) to any of the {len(keys)} pictures the emulator showed")
        snaps = [int(v) for v in re.findall(r"screen: snapshot in (\d+) us", rig.log_plain())]
        expect(len(snaps) >= 2, "no `screen: snapshot in … us` log lines")
        lab.note("measurements.txt", f"screen snapshots (log): {', '.join(f'{v} us' for v in snaps)}; /dev/screen.png {len(png)} bytes")

        nested = stack_after(lab, nested_done)
        mark = rig.mark()
        out = fake.ok("cat /README.md | grep -i -n station | sort -r | head -n 3; grep -c . /README.md | sort")
        expect(len(out.strip().splitlines()) >= 2, f"pipeline over /README.md: {out!r}")
        pipe_done = rig.mark()

        # the bot presses a key and taps: the screen follows
        rig.settle(8)
        fake.ok("screenshot /tmp/home.png")
        mark = rig.mark()
        fake.ok("key C")
        lab.wait(r"ui: route Settings", mark, timeout=60)
        rig.wait_text("Brightness", timeout=60)
        rig.shot("settings_by_key_C")
        fake.ok("screenshot /tmp/settings.png")
        home_png, settings_png = fake.download("/tmp/home.png")[1], fake.download("/tmp/settings.png")[1]
        fake.ok("rm /tmp/home.png /tmp/settings.png")
        expect(rgb565_key(png_to_rgb(home_png)[2]) != rgb565_key(png_to_rgb(settings_png)[2]), "`key C` did not change the screen")
        hits = rig.scroll_to_text("About")
        rig.settle(5)
        x, y, w, h = rig.find_text("About")[0]
        fake.ok(f"tap {x + w // 2} {y + h // 2}")
        rig.wait_text("Free RAM", timeout=60)
        rig.shot("about_by_tap")
        fake.ok("screenshot /tmp/about.png")
        expect(rgb565_key(png_to_rgb(fake.download("/tmp/about.png")[1])[2]) != rgb565_key(png_to_rgb(settings_png)[2]),
               "`tap` on About did not change the screen")
        fake.ok("rm /tmp/about.png")
        mark = rig.mark()
        fake.ok("key A; key A")
        lab.wait(r"ui: route Home", mark, timeout=60)
        code, _, err = fake.exec("tap 1")
        expect(code != 0 and "usage: tap X Y" in err, f"`tap 1`: exit {code}, {err!r}")

        # cancel a running command; the shell is free afterwards and the rest did not run
        mark = rig.mark()
        nap = fake.enqueue({"kind": "shell", "command": "sleep 60; echo late > /home/late.txt"})
        lab.wait(r"cloud: request \d+ Shell", mark, timeout=120)
        t0 = lab.emu_s()
        p = fake.ctl("cancel", nap, check=True)
        r = fake.result(nap, wait=120)
        took = lab.emu_s() - t0
        exit_ev = r.get("exit") or {}
        expect(exit_ev.get("aborted") is True, f"the cancelled command did not report an aborted exit: {json.dumps(r)[:600]}")
        expect(took < 20, f"the cancel took {took:.1f} emulated seconds")
        code, out, _ = fake.exec("echo ok; ls /home")
        expect(code == 0 and out.startswith("ok\n") and "late.txt" not in out, f"after the cancel: {code} {out!r}")
        lab.note("measurements.txt", f"cancel of `sleep 60`: aborted exit after {took:.2f} emulated s ({exit_ev.get('abortReason')})")

        # what a file in /tmp (the RAM disk) costs, and in which heap
        h0 = mem_console(rig)
        fake.ok("head -c 102400 /dev/urandom > /tmp/blob.bin")
        h1 = mem_console(rig)
        fake.ok("rm /tmp/blob.bin")
        h2 = mem_console(rig)
        lab.note("measurements.txt", f"MEM console, 100 KiB written to /tmp             {mem_text(h1)}")
        lab.note("measurements.txt", f"    that is internal {h1[0] - h0[0]:+} B, psram {h1[2] - h0[2]:+} B; after rm: internal free {h2[0]}, psram free {h2[2]}")
        if h0[0] - h1[0] > 16_384:
            lab.finding(f"/tmp keeps file data in internal RAM: 100 KiB written to /tmp/blob.bin took {h0[0] - h1[0]} B of the internal heap "
                        f"({h0[0]} -> {h1[0]} B free, low-water mark {h1[1]} B) and {h0[2] - h1[2]} B of PSRAM")
        expect(abs(h2[0] - h0[0]) < 4096 and abs(h2[2] - h0[2]) < 16_384, f"removing the /tmp file did not give the memory back: {h0} -> {h2}")

        # /proc/meminfo against the console's numbers
        info = dict(re.findall(r"(\w+):\s+(\d+) B", fake.ok("cat /proc/meminfo")))
        info = {k: int(v) for k, v in info.items()}
        now = mem_console(rig)
        expect(0 < info["InternalMinFree"] <= info["InternalFree"] < 150_000 and info["InternalFree"] > 40_000, f"/proc/meminfo: {info}")
        expect(PSRAM_TOTAL - 1_200_000 < info["PsramMinFree"] <= info["PsramFree"] < info["PsramTotal"] == PSRAM_TOTAL, f"/proc/meminfo: {info}")
        expect(abs(info["InternalFree"] - now[0]) < 16_000 and info["InternalMinFree"] >= now[1], f"/proc/meminfo {info} against the console {now}")
        lab.note("measurements.txt", "/proc/meminfo                                    " + "  ".join(f"{k} {v}" for k, v in info.items()))
        lab.note("measurements.txt", f"MEM console, after the shell work                {mem_text(now)}")
        piped = stack_after(lab, pipe_done)
        lab.note("measurements.txt", f"STACK main high-water: {base_stack[0]} of {base_stack[1]} B connected and idle; "
                                     f"{nested[0]} after the nested command; {piped[0]} after the sort/grep pipeline")
        lab.note("measurements.txt", f"STACK core 1 high-water: {base_stack[2]} of {base_stack[3]} B; {nested[2]}; {piped[2]}")
        expect(piped[0] < piped[1] - 4096, f"the main stack is nearly exhausted: {piped}")
        expect(fake.wait_online() == machine, "the machine id changed")
        lab.finish()


# ------------------------------------------------------------------------------------------ (d)
@test
def test_d_big_file_and_resilience(port):
    """A 2 MiB file up and down (SHA-256), heap during the upload, five more uploads in the same
    session; then a dropped stream, an expired token, a reset and a power cycle: same computer,
    files intact, no sign-in."""
    with Lab("d_resilience", port) as lab:
        rig, fake = lab.rig, lab.fake
        machine = lab.boot_signed_in()
        fake.ok("cat > /home/note.txt <<'EOF'\nline one\nline two\nEOF")
        before = mem_console(rig)
        lab.note("measurements.txt", f"MEM console, connected, before the upload        {mem_text(before)}")
        df0 = fake.ok("df /home")

        # upload 2 MiB of random data; ask the console for the heaps while it runs
        data = random.Random(20261209).randbytes(2 * 1024 * 1024)
        want = sha256(data)
        b64 = __import__("base64").b64encode(data).decode()

        def upload(path):
            """One upload with the console answering `mem` throughout: -> (emulated s, wall s,
            the lowest value of each heap number seen meanwhile)."""
            t0, w0 = lab.emu_s(), time.time()
            up = fake.enqueue({"kind": "upload", "path": path, "data_b64": b64})
            during = []
            while True:
                r = fake.get(f"requests/{up}?events=0")
                if r.get("state") == "done": break
                if time.time() - w0 > 900: raise Failure(f"the upload to {path} is not done after 900 s (state {r.get('state')})")
                try:
                    during.append(mem_console(rig))
                except Failure:
                    st = rig.emu.get_state()
                    raise Failure(f"[{lab.name}] the station stopped answering `mem` on its console during the upload to {path} (request state "
                                  f"{r.get('state')}, emulated time {st['time']:.0f} s, emulator speed {st.get('speed')}); "
                                  f"last log line: {rig.log_plain()[-200:].strip().splitlines()[-1]}") from None
                time.sleep(2)
            expect(not r.get("error") and r.get("outcome") == "ok", f"upload to {path}: {r.get('outcome')} {r.get('error')}")
            expect(r.get("upload_bytes") in (None, len(data)), f"upload_bytes {r.get('upload_bytes')}")
            expect(during, f"no `mem` answer on the console while the upload to {path} ran")
            return lab.emu_s() - t0, time.time() - w0, tuple(min(h[i] for h in during) for i in range(4)), len(during)

        up_s, up_wall, low, samples = upload("/home/big.bin")
        after = mem_console(rig)
        lab.note("measurements.txt", f"MEM console, during the 2 MiB upload (lowest of {samples:2}) {mem_text(low)}")
        lab.note("measurements.txt", f"MEM console, after the upload                    {mem_text(after)}")
        expect(low[1] > 16_000, f"internal heap low-water mark during the upload: {low[1]} B")

        t0, w0 = lab.emu_s(), time.time()
        r, back = fake.download("/home/big.bin", wait=900)
        down_s, down_wall = lab.emu_s() - t0, time.time() - w0
        expect(not r.get("error"), f"download: {r.get('error')}")
        expect(len(back) == len(data) and sha256(back) == want, f"the 2 MiB file came back different: {len(back)} bytes, sha256 {sha256(back)} != {want}")
        lab.note("measurements.txt", f"upload 2 MiB: {up_s:.1f} emulated s ({len(data) / 1024 / up_s:.0f} KiB/s; {up_wall:.0f} s wall); "
                                     f"download: {down_s:.1f} emulated s ({len(data) / 1024 / down_s:.0f} KiB/s; {down_wall:.0f} s wall, {r.get('file_chunks')} chunks)")
        lab.note("measurements.txt", f"MEM console, after the download                  {mem_text(mem_console(rig))}")
        ls = fake.ok("ls -l /home")
        expect(re.search(r"2097152\b.*big\.bin", ls), f"ls -l /home:\n{ls}")
        df1 = fake.ok("df /home")

        def used(df):
            m = re.search(r"^\S+\s+(\d+)\s+(\d+)\s+(\d+)", df.split("\n", 1)[1], re.M)
            if not m: raise Failure(f"df output:\n{df}")
            return int(m.group(2))
        expect(used(df1) - used(df0) >= 2048, f"df does not count the file (1K blocks used {used(df0)} -> {used(df1)}):\n{df1}")
        lab.note("measurements.txt", f"df /home after the upload: {' '.join(df1.splitlines()[1].split())}")
        code, out, _ = fake.exec("sha256sum /home/big.bin", wait=600)
        if code == 0:
            expect(out.split()[0] == want, f"sha256sum on the station: {out!r}")

            def intact():
                return fake.ok("sha256sum /home/big.bin", wait=600).split()[0] == want
        else:
            def intact():
                return sha256(fake.download("/home/big.bin", wait=900)[1]) == want

        # again and again: network receive and flash writes at the same time (this once
        # deadlocked the two cores); the console must answer throughout
        repeats = 5 if up_s < 60 else 1
        times = []
        for i in range(repeats):
            e, w, low_i, _ = upload("/home/again.bin" if i % 2 == 0 else "/home/big.bin")
            times.append(e)
            low = tuple(min(a, b) for a, b in zip(low, low_i))
        lab.note("measurements.txt", f"{repeats} more 2 MiB upload(s) in the same session: {', '.join(f'{t:.1f}' for t in times)} emulated s; "
                                     f"lowest heaps over all uploads {mem_text(low)}")
        expect(fake.ok("sha256sum /home/again.bin", wait=600).split()[0] == want, "/home/again.bin differs from what was uploaded")
        fake.ok("rm /home/again.bin")
        expect(intact(), "/home/big.bin differs after the repeated uploads")
        lab.note("measurements.txt", f"MEM console, after the repeated uploads          {mem_text(mem_console(rig))}")

        # the Watch stream is cut: the station dials again and serves the next request
        mark = rig.mark()
        fake.ctl("drop-watch", "--how", "abort", check=True)
        lab.wait(r"cloud: reconnecting in ", mark, timeout=240)
        lab.wait(r"cloud: online as a computer", mark, timeout=240)
        expect(fake.ok("echo two") == "two\n", "echo after the dropped stream")
        mark = rig.mark()
        fake.ctl("drop-watch", check=True)                     # "unavailable": the backend restarts
        lab.wait(r"cloud: online as a computer", mark, timeout=240)
        expect(fake.ok("echo three") == "three\n", "echo after the second drop")

        # the access token stops working: the next command works; and when the computer's
        # credential is rejected too, a new one needs the user's token, which is refreshed first
        fake.ctl("expire-access", check=True)
        expect(fake.ok("echo four") == "four\n", "echo after the access token expired")
        refreshes = len(fake.log("/oauth/token"))
        mark = rig.mark()
        fake.ctl("revoke-credential", check=True)
        lab.poll("a token refresh", lambda: len(fake.log("/oauth/token")) > refreshes, timeout=240)
        lab.wait(r"cloud: online as a computer", mark, timeout=240)
        expect(fake.ok("echo five") == "five\n", "echo after the token refresh")
        expect(len(fake.get("sessions")) == 1, f"sessions on the backend: {fake.get('sessions')}")

        # the reset button
        registers = fake.computer()["register_count"]
        mark = lab.reset()
        lab.wait(r"cloud: signed in", mark, timeout=240)
        lab.wait(r"cloud: online as a computer", mark, timeout=240)
        lab.poll("the station to register again", lambda: fake.computer()["register_count"] > registers, timeout=120)
        expect(fake.wait_online() == machine, "another machine id after the reset")
        text = rig.log_plain(mark)
        expect("ui: route SignIn" not in text and "signin:" not in text and "fs: flash formatted" not in text,
               "after the reset the station asked to sign in or formatted its flash")
        expect("fs: flash mounted" in text, "no `fs: flash mounted` after the reset")
        expect(fake.ok("cat /home/note.txt") == "line one\nline two\n", "the heredoc file after the reset")
        expect(intact(), "/home/big.bin changed over the reset")
        rig.settle(5)
        rig.shot("home_after_reset")

        # power off, power on: a new emulator on the flash image
        registers = fake.computer()["register_count"]
        lab.power_cycle()
        rig = lab.rig
        lab.wait(r"cloud: signed in", 0, timeout=240)
        lab.wait(r"cloud: online as a computer", 0, timeout=240)
        lab.poll("the station to register again", lambda: fake.computer()["register_count"] > registers, timeout=120)
        expect(fake.wait_online() == machine, "another machine id after the power cycle")
        text = rig.log_plain()
        expect("ui: route SignIn" not in text and "signin:" not in text and "fs: flash formatted" not in text,
               "after the power cycle the station asked to sign in or formatted its flash")
        expect(fake.ok("cat /home/note.txt") == "line one\nline two\n", "the heredoc file after the power cycle")
        expect(intact(), "/home/big.bin changed over the power cycle")
        rig.settle(5)
        rig.shot("home_after_power_cycle")
        expect(len(fake.get("logins")) == 1, "more than one login in the station's life")
        lab.finish()


# ------------------------------------------------------------------------------------------ (c)
REFUSED = "not approved"
TURNED_OFF = "Local tools are turned off"     # the station's own veto ("Bot access: Deny")


@test
def test_e_permissions_server(port):
    """Bot access with a backend that decides (the default): ask -> refused unless approved;
    switched to Allow on the device -> runs; Deny -> nothing runs, whatever the backend marks as
    approved (the station's veto)."""
    with Lab("e_permissions", port) as lab:
        rig, fake = lab.rig, lab.fake
        lab.boot_signed_in()
        fake.approved = False
        comp = fake.computer()
        expect(comp["permission"] == "ask" and comp["hello"]["server_authoritative"] is True, f"computer: {comp['permission']} {comp['hello']}")

        def refused(command, why=REFUSED, approve=None):
            code, out, err = fake.exec(command, approve=approve)
            expect(code == 125 and out == "" and why in err, f"`{command}` should have been refused ({why}): exit {code}, {out!r}, {err!r}")

        def runs(command, expected, approve=False):
            code, out, err = fake.exec(command, approve=approve)
            expect((code, out) == (0, expected), f"`{command}`: exit {code}, {out!r}, {err!r}")

        # ask: nothing runs without the user's approval
        refused("echo no > /home/ask.txt")
        runs("echo approved; ls /home", "approved\n", approve=True)
        expect(fake.read("/home/ask.txt") is None, "a Read request without approval was answered")
        # Allow, chosen on the device
        lab.set_bot_access("Allow", "always")
        runs("echo always", "always\n")
        # Deny
        lab.set_bot_access("Deny", "never")
        refused("echo no > /home/never.txt", why=TURNED_OFF)
        # ... also what the backend marks as approved by the user in the app: Deny is absolute
        refused("echo approved anyway > /home/never2.txt", why=TURNED_OFF, approve=True)
        lab.note("permissions.txt", "Bot access = Deny: a request marked approved by the backend is refused by the station (local veto)")
        # back to Ask; the refused commands left nothing behind
        lab.set_bot_access("Ask", "ask")
        refused("echo no")
        runs("ls /home", "", approve=True)          # neither never.txt nor never2.txt exists
        rig.expect_no_log(r"cloud: asking permission")
        lab.finish()


@test
def test_f_permission_dialog(port):
    """A backend that leaves the decision to the station: the dialog appears; Allow once runs
    the command, Deny refuses it, no answer refuses it after the time-out, Always allow sticks."""
    with Lab("f_permission_dialog", port) as lab:
        rig, fake = lab.rig, lab.fake
        fake.ctl("config", "server_authoritative=false", check=True)
        lab.boot_signed_in()
        fake.approved = False
        hello = fake.computer()["hello"]
        expect(hello["server_authoritative"] is False and hello["standing"] == "ask", f"hello: {hello}")

        def ask(command, label):
            """Queue the command and wait for the dialog that names it."""
            mark = rig.mark()
            rid = fake.enqueue({"kind": "shell", "command": command})
            lab.wait(r"cloud: asking permission \d+", mark, timeout=120)
            rig.wait_text("Allow the bot?", timeout=60)
            rig.settle(5)
            shot = rig.shot(label)
            for text in ("Deny", "Allow once", "Always allow"):
                expect(rig.find_text(text, shot), f"the permission dialog lacks {text!r} ({shot})")
            for text in ("Allow the bot to run commands", command[:9]):     # the question, and what is asked for
                if not rig.find_text(text, shot):
                    lab.finding(f"the permission dialog for `{command}` does not show {text!r} (covered or missing): {shot}")
            return rid, mark

        # allow once
        rid, mark = ask("echo once", "dialog_once")
        rig.tap_text("Allow once")
        r = fake.result(rid)
        expect((r.get("stdout"), r.get("exit_code")) == ("once\n", 0), f"allowed once: {json.dumps(r)[:400]}")
        rig.wait_no_text("Allow the bot?", timeout=30)
        # deny
        rid, mark = ask("echo no > /home/denied.txt", "dialog_deny")
        lab.tap_last("Deny")
        r = fake.result(rid)
        expect(REFUSED in (r.get("error") or "") and r.get("exit_code") is None, f"denied: {json.dumps(r)[:400]}")
        rig.wait_no_text("Allow the bot?", timeout=30)
        # nobody answers: refused after the prompt's time-out (60 emulated seconds)
        t0 = lab.emu_s()
        rid, mark = ask("echo late > /home/unanswered.txt", "dialog_unanswered")
        r = fake.result(rid, wait=600)
        waited = lab.emu_s() - t0
        expect(REFUSED in (r.get("error") or ""), f"unanswered: {json.dumps(r)[:400]}")
        expect(50 <= waited <= 80, f"the unanswered request was refused after {waited:.1f} emulated seconds, expected about 60")
        rig.wait_no_text("Allow the bot?", timeout=30)
        rig.shot("dialog_withdrawn")
        lab.note("permissions.txt", f"unanswered permission request refused after {waited:.1f} emulated s")
        # always: this one runs, the next does not ask, the backend is told
        rid, mark = ask("echo always", "dialog_always")
        rig.tap_text("Always allow")
        r = fake.result(rid)
        expect(r.get("stdout") == "always\n", f"always allow: {json.dumps(r)[:400]}")
        rig.wait_no_text("Allow the bot?", timeout=30)
        mark = rig.mark()
        code, out, err = fake.exec("ls /home")
        expect(code == 0 and "denied.txt" not in out and "unanswered.txt" not in out, f"after Always allow: {code} {out!r} {err!r}")
        expect("asking permission" not in rig.log_plain(mark), "asked again after Always allow")
        lab.poll("the backend to learn the new standing permission", lambda: fake.computer().get("permission") == "always", timeout=120)
        lab.finish()


# ------------------------------------------------------------------------------------------ (h)
def sine(hz, seconds, amp=8000, rate=16000):
    return [int(amp * math.sin(2 * math.pi * hz * i / rate)) for i in range(int(seconds * rate))]


@test
def test_h_backlight_dims(port):
    """The backlight is turned down when nobody uses the station (station::dim): Home dims after
    half a minute and goes dark after five, a key or a touch brings the light back at once and
    does nothing else, a bot's request lights the screen. (Test images are built with dimming
    off; this test switches it on at the console.)"""
    with Lab("h_backlight", port) as lab:
        rig, fake = lab.rig, lab.fake
        lab.boot_signed_in()
        light = lambda: rig.emu.get_state()["board"]["backlight"]
        full = light()
        expect(full > 0.4, f"the backlight is at {full:.2f} with the user's brightness")
        mark = rig.mark()
        rig.emu.serial("dim on")
        rig.wait_log(r"console: dimming on", timeout=30, since=mark)
        t0 = lab.emu_s()
        rig.wait_log(r"ui: backlight Dim", timeout=120, since=mark)
        dim_after = lab.emu_s() - t0
        rig.emu.sleep_emu(0.5)
        dimmed = light()
        expect(25 <= dim_after <= 40, f"dimmed {dim_after:.1f} emulated s after the last activity")
        expect(0.02 < dimmed < full - 0.1, f"dimmed backlight {dimmed:.2f} (full {full:.2f})")
        rig.shot("home_dimmed")
        # key C would open Settings: on a dimmed screen it only brings the light back
        mark2 = rig.mark()
        rig.key("C")
        rig.wait_log(r"ui: backlight Full", timeout=30, since=mark2)
        rig.emu.sleep_emu(0.5)
        expect(abs(light() - full) < 0.02, f"backlight {light():.2f} after the key (full {full:.2f})")
        expect("ui: route Settings" not in rig.log_plain(mark2), "the key that woke the screen opened Settings")
        # five minutes on Home: dark; a bot's request lights the screen
        mark3 = rig.mark()
        rig.wait_log(r"ui: backlight Off", timeout=600, since=mark3)
        rig.emu.sleep_emu(0.5)
        off = light()
        expect(off < 0.02, f"backlight {off:.2f} after five minutes on Home")
        mark4 = rig.mark()
        code, out, _ = fake.exec("echo lights")
        expect(code == 0 and out.strip() == "lights", f"a command while the screen is dark: {code} {out!r}")
        rig.wait_log(r"ui: backlight Full", timeout=30, since=mark4)
        lab.note("measurements.txt", f"backlight: user's brightness {full:.2f}; dimmed to {dimmed:.2f} after {dim_after:.1f} emulated s; "
                                     f"dark ({off:.2f}) after five minutes on Home; a key and a bot's request bring it back")
        lab.finish()


@test
def test_g_sound(port):
    """Sound through the shell: `tone` and `play` come out of the emulated speaker, `rec`
    records a tone played into the emulated microphone."""
    with Lab("g_sound", port) as lab:
        rig, fake = lab.rig, lab.fake
        lab.boot_signed_in()
        rig.speaker_capture()
        unavailable = []

        def heard(label, hz):
            pcm, rate = rig.speaker_capture()
            level = tone_level(pcm, rate, hz) if pcm else 0.0
            lab.note("sound.txt", f"{label}: {len(pcm)} samples at {rate} Hz from the speaker, {hz} Hz level {level:.0f}")
            return len(pcm), rate, level

        # tone
        code, out, err = fake.exec("tone 880 600")
        if code != 0:
            unavailable.append(f"`tone 880 600`: exit {code}: {err.strip()}")
        else:
            n, rate, level = heard("tone 880 600", 880)
            expect(rate and n >= 0.4 * rate and level > 100, f"`tone 880 600` succeeded but the speaker carried {n} samples at {rate} Hz, 880 Hz level {level:.0f}")
        # play a WAV file
        wav_path = os.path.join(lab.dir, "play_1000hz.wav")
        with wave.open(wav_path, "wb") as w:
            w.setnchannels(1); w.setsampwidth(2); w.setframerate(16000)
            w.writeframes(struct.pack("<16000h", *sine(1000, 1.0)))
        with open(wav_path, "rb") as f: r = fake.upload("/tmp/t.wav", f.read())
        expect(not r.get("error"), f"upload of the WAV: {r.get('error')}")
        rig.speaker_capture()
        code, out, err = fake.exec("play /tmp/t.wav")
        if code != 0:
            unavailable.append(f"`play /tmp/t.wav`: exit {code}: {err.strip()}")
        else:
            n, rate, level = heard("play 1 s of 1000 Hz", 1000)
            expect(rate and n >= 0.8 * rate and level > 1000, f"`play` succeeded but the speaker carried {n} samples at {rate} Hz, 1000 Hz level {level:.0f}")
        # record: a 2 kHz tone goes into the microphone while `rec` runs
        mark = rig.mark()
        rid = fake.enqueue({"kind": "shell", "command": "rec /tmp/r.wav 3"})
        lab.wait(r"cloud: request \d+ Shell", mark, timeout=120)
        rig.play_pcm(sine(2000, 4.0))
        r = fake.result(rid, wait=300)
        if r.get("exit_code") != 0:
            unavailable.append(f"`rec /tmp/r.wav 3`: exit {r.get('exit_code')}: {(r.get('stderr') or r.get('error') or '').strip()}")
        else:
            rr, data = fake.download("/tmp/r.wav")
            expect(not rr.get("error") and data[:4] == b"RIFF", f"download of the recording: {rr.get('error')}")
            rec_path = os.path.join(lab.dir, "recorded.wav")
            with open(rec_path, "wb") as f: f.write(data)
            with wave.open(rec_path, "rb") as w:
                rate, ch, width, n = w.getframerate(), w.getnchannels(), w.getsampwidth(), w.getnframes()
                pcm = struct.unpack(f"<{n * ch}h", w.readframes(n))[::ch] if width == 2 else ()
            level, other = tone_level(pcm, rate, 2000), tone_level(pcm, rate, 3100)
            lab.note("sound.txt", f"rec 3 s: {n} frames at {rate} Hz, {ch} channel(s); 2000 Hz level {level:.0f}, 3100 Hz level {other:.0f}")
            expect(width == 2 and 2.5 * rate <= n <= 3.5 * rate, f"the recording has {n} frames at {rate} Hz")
            expect(level > 1000 and level > 10 * other, f"the 2 kHz tone is not in the recording: level {level:.0f} (3.1 kHz: {other:.0f})")
        # the station still works, whatever the audio commands did
        expect(fake.ok("echo sound") == "sound\n", "echo after the audio commands")
        lab.finish()
        if unavailable:
            for line in unavailable: lab.note("sound.txt", "NOT AVAILABLE " + line)
            raise Skip("; ".join(unavailable))


# ------------------------------------------------------------------------------------------ soak
@opt_in
def test_soak_cloud(port):
    """Signed in and connected for SOAK_MINUTES (default 30) emulated minutes with one request a
    minute: heaps flat, no reconnect storm, no violation."""
    minutes = float(os.environ.get("SOAK_MINUTES", "30"))
    with Lab("soak", port) as lab:
        rig, fake = lab.rig, lab.fake
        machine = lab.boot_signed_in()
        commands = ["ls /", "cat /proc/meminfo", "echo soak $(date) > /tmp/soak.txt; cat /tmp/soak.txt"]
        t0 = lab.emu_s()
        done, minute = 0, 0
        wall_end = time.time() + minutes * 60 * 8 + 600
        while True:
            now = lab.emu_s() - t0
            if now >= minutes * 60: break
            if time.time() > wall_end: raise Failure(f"the emulator is too slow for the soak: {now / 60:.1f} of {minutes} minutes")
            if now >= minute * 60:
                command = commands[minute % len(commands)]
                code, out, err = fake.exec(command, wait=300)
                expect(code == 0 and out, f"minute {minute}: `{command}`: exit {code}, {out!r}, {err!r}")
                done += 1
                minute += 1
                with open(os.path.join(lab.dir, "progress.txt"), "w") as f:
                    f.write(f"{now / 60:.1f} of {minutes:.0f} emulated minutes, {done} requests, wall {time.strftime('%H:%M:%S')}\n")
            time.sleep(1)
        rig.settle(5)
        rig.shot("after_soak")
        text = rig.log_plain()
        heaps = [(int(m.group(1)), *(int(m.group(i)) for i in range(2, 6))) for m in re.finditer(
            r"\((\d+)\) - MEM idle\s+internal free\s+(\d+) \(min\s+(\d+)\)\s+psram free\s+(\d+) \(min\s+(\d+)\)", text)]
        start_ms = t0 * 1000
        early = [h for h in heaps if h[0] >= start_ms + min(5.0, minutes / 3) * 60_000][:6]
        late = heaps[-6:]
        expect(len(early) == 6 and len(heaps) > 12, f"only {len(heaps)} MEM idle heartbeats")

        def median(rows, i): return sorted(r[i] for r in rows)[len(rows) // 2]
        e, l = [median(early, i) for i in range(1, 5)], [median(late, i) for i in range(1, 5)]
        reconnects = len(re.findall(r"cloud: reconnecting in", text))
        with open(os.path.join(lab.dir, "heap.txt"), "w") as f:
            for h in heaps: f.write("t %8d ms  internal free %d min %d  psram free %d min %d\n" % h)
            f.write(f"\n{minutes:.0f} emulated minutes, {done} requests, {reconnects} reconnect(s), {len(heaps)} heartbeats\n")
            f.write(f"around minute {min(5.0, minutes / 3):.1f} (median of 6): {mem_text(e)}\n")
            f.write(f"at the end      (median of 6): {mem_text(l)}\n")
        expect(abs(l[0] - e[0]) <= 1536, f"internal heap drifted: {e[0]} -> {l[0]}")
        expect(abs(l[2] - e[2]) <= 8192, f"PSRAM heap drifted: {e[2]} -> {l[2]}")
        expect(reconnects <= 3, f"{reconnects} reconnects in {minutes:.0f} minutes")
        expect(fake.wait_online() == machine, "the machine id changed")
        expect(len(fake.get("logins")) == 1, "the station signed in again during the soak")
        lab.finish()


# ------------------------------------------------------------------------------------------
def main():
    # `--one NAME PORT`: run a single test in this process (how the runner starts them)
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
    chosen = [t for t in TESTS if (any(w in t.__name__ for w in words) if words or t.__name__ in OPT_IN else True)]
    if os.environ.get("SOAK") and not words:
        chosen = TESTS
    if not chosen:
        print(f"no cloud test matches {words}; tests: {', '.join(t.__name__ for t in TESTS)}")
        sys.exit(2)
    for path in (CLOUD_IMAGE, os.environ.get("FAKEGROK", os.path.join(ROOT, ".target/host/release/fakegrok"))):
        if not os.path.exists(path):
            print(f"{path} is missing: run tests/run.sh cloud without SKIP_BUILD")
            sys.exit(2)
    started = time.time()
    if os.environ.get("PROVISION") or not os.path.exists(KV_CACHE):
        print(f"== WiFi provisioning by sound (once; cached in {KV_CACHE})", flush=True)
        try:
            provision(PORT_BASE + len(TESTS))
        except (Failure, FakeError) as e:
            print(f"FAILURE: provisioning: {e}")
            sys.exit(1)

    results = {}
    only_opt_in = all(t.__name__ in OPT_IN for t in chosen)
    summary = open(os.path.join(EVIDENCE, "cloud_results_soak.txt" if only_opt_in else "cloud_results.txt"), "w")   # what this run printed, kept

    def say(text):
        print(text, flush=True)
        summary.write(text + "\n")
        summary.flush()
    say(f"cloud tests, {time.strftime('%Y-%m-%d %H:%M:%S')}, image {CLOUD_IMAGE} of {time.strftime('%H:%M:%S', time.localtime(os.path.getmtime(CLOUD_IMAGE)))}")
    for i, t in enumerate(TESTS):
        if t not in chosen: continue
        t0 = time.time()
        # one process per test, one test at a time: they share the backend's ports
        p = subprocess.run([sys.executable, os.path.abspath(__file__), "--one", t.__name__, str(PORT_BASE + i)],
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
    count = lambda what: sum(1 for v in results.values() if v == what)
    say(f"\n{count('pass')} passed, {count('fail')} failed, {count('skip')} skipped in {time.time() - started:.0f} s; "
        f"evidence in {EVIDENCE}/cloud_*")
    sys.exit(1 if count("fail") else 0)


if __name__ == "__main__":
    main()
